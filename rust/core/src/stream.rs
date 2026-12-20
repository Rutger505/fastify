use std::io::{Read, Seek, SeekFrom};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use librespot_audio::{AudioDecrypt, AudioFile, Range, StreamLoaderController};
use librespot_core::audio_key::AudioKey;

use crate::CoreError;
use crate::normalisation::NormalisationData;

/// Spotify prefixes Ogg files with a 0xa7-byte header; the real Ogg stream starts after it.
const SPOTIFY_OGG_HEADER_END: u64 = 0xa7;
/// ExoPlayer's Ogg seeker reads the last page (max ~64 KiB) for the duration before playing.
const TAIL_BYTES: u64 = 128 * 1024;
/// Half the window fetched around an estimated seek target; covers its bisection steps.
const MIN_WARM_HALF_WINDOW: u64 = 256 * 1024;
/// Dropped streams finishing their download in the background at the same time.
const MAX_FINISHING: usize = 2;

static FINISHING: AtomicUsize = AtomicUsize::new(0);

type Reader = AudioDecrypt<AudioFile>;

/// Decrypted, seekable view of one audio file. Reads block until the bytes are downloaded.
/// A streamed file is saved to the cache once fully downloaded; dropping the stream before that
/// hands the download to a background thread so a partly played track still ends up cached.
#[derive(uniffi::Object)]
pub struct TrackStream {
    inner: Mutex<Option<Reader>>,
    loader: Option<StreamLoaderController>,
    track_id: String,
    file_len: u64,
    bytes_per_second: u64,
    cached: bool,
    discard: AtomicBool,
}

impl TrackStream {
    pub fn new(track_id: &str, file: AudioFile, key: AudioKey, bytes_per_second: usize, cached: bool) -> Result<Self, CoreError> {
        let loader = file.get_stream_loader_controller().map_err(CoreError::from)?;
        loader.set_stream_mode();
        Ok(Self {
            inner: Mutex::new(Some(AudioDecrypt::new(Some(key), file))),
            file_len: loader.len() as u64,
            loader: (!cached).then_some(loader),
            track_id: track_id.to_string(),
            bytes_per_second: bytes_per_second as u64,
            cached,
            discard: AtomicBool::new(false),
        })
    }

    fn downloading(&self) -> Option<&StreamLoaderController> {
        self.loader.as_ref().filter(|l| !l.range_available(Range::new(0, l.len())))
    }

    fn fetch(&self, loader: &StreamLoaderController, start: u64, end: u64) -> bool {
        let end = end.min(self.file_len);
        if start >= end {
            return true;
        }
        let range = Range::new(start as usize, (end - start) as usize);
        let available = loader.range_available(range);
        if !available {
            loader.fetch(range);
        }
        available
    }
}

/// Byte offset in the file where `start_ms` roughly lies (nominal bitrate; Ogg Vorbis is VBR).
fn estimated_offset(start_ms: u64, bytes_per_second: u64, file_len: u64) -> u64 {
    (SPOTIFY_OGG_HEADER_END + start_ms.saturating_mul(bytes_per_second) / 1000).min(file_len)
}

fn warm_half_window(file_len: u64) -> u64 {
    MIN_WARM_HALF_WINDOW.max(file_len / 20)
}

impl Drop for TrackStream {
    fn drop(&mut self) {
        if self.discard.load(Ordering::SeqCst) || self.downloading().is_none() {
            return;
        }
        let Some(reader) = self.inner.get_mut().ok().and_then(Option::take) else {
            return;
        };
        let track_id = std::mem::take(&mut self.track_id);
        if FINISHING.fetch_add(1, Ordering::SeqCst) >= MAX_FINISHING {
            FINISHING.fetch_sub(1, Ordering::SeqCst);
            log::debug!("{track_id}: stream closed mid-download, {MAX_FINISHING} downloads already finishing: partial download dropped");
            return;
        }
        log::debug!("{track_id}: stream closed mid-download, finishing it in the background for the cache");
        let spawned = std::thread::Builder::new()
            .name("finish-download".into())
            .spawn(move || {
                let started = Instant::now();
                match finish_download(reader) {
                    Ok(()) => log::debug!("{track_id}: background download complete in {} ms", started.elapsed().as_millis()),
                    Err(e) => log::warn!("{track_id}: background download failed, not cached: {e}"),
                }
                FINISHING.fetch_sub(1, Ordering::SeqCst);
            });
        if let Err(e) = spawned {
            FINISHING.fetch_sub(1, Ordering::SeqCst);
            log::warn!("can't start background download thread: {e}");
        }
    }
}

/// Reading to the end makes librespot fetch the missing ranges and commit the file to the cache.
fn finish_download(mut reader: Reader) -> std::io::Result<()> {
    reader.seek(SeekFrom::Start(0))?;
    std::io::copy(&mut reader, &mut std::io::sink()).map(|_| ())
}

#[uniffi::export]
impl TrackStream {
    /// Length of the Ogg stream in bytes.
    pub fn length(&self) -> u64 {
        self.file_len.saturating_sub(SPOTIFY_OGG_HEADER_END)
    }

    /// Whether this stream is served entirely from disk.
    pub fn is_cached(&self) -> bool {
        self.cached
    }

    /// Volume normalisation data from the Spotify header (before the Ogg stream). Cached files
    /// keep the whole file, header included. None: values not usable (non-finite). Blocks until
    /// the first bytes are there when streaming.
    pub fn normalisation(&self) -> Result<Option<NormalisationData>, CoreError> {
        let mut inner = self.inner.lock().map_err(CoreError::other)?;
        let inner = inner.as_mut().ok_or_else(closed)?;
        let data = NormalisationData::read_from(inner)?;
        log::debug!("normalisation header (cached {}): {data:?}", self.cached);
        Ok(data)
    }

    /// Read up to `max` bytes at `offset` (relative to the Ogg stream). Empty result = end.
    pub fn read(&self, offset: u64, max: u32) -> Result<Vec<u8>, CoreError> {
        let length = self.length();
        if offset >= length {
            return Ok(Vec::new());
        }
        let want = (max as u64).min(length - offset) as usize;
        let mut buf = vec![0u8; want];
        let mut inner = self.inner.lock().map_err(CoreError::other)?;
        let inner = inner.as_mut().ok_or_else(closed)?;
        inner.seek(SeekFrom::Start(SPOTIFY_OGG_HEADER_END + offset))?;
        let mut filled = 0;
        while filled < want {
            match inner.read(&mut buf[filled..])? {
                0 => break,
                n => filled += n,
            }
        }
        buf.truncate(filled);
        Ok(buf)
    }

    /// Don't finish the download in the background when this stream is dropped (logout, or a
    /// duplicate of a stream that is already downloading the same file).
    pub fn discard_download(&self) {
        self.discard.store(true, Ordering::SeqCst);
    }

    /// Start fetching what ExoPlayer reads before the first sample, without blocking: the last
    /// page (duration) and, for a start past 0 (trim), the bytes around that position its seek
    /// bisects over. Without this each of those reads waits for its own CDN round trip.
    /// No-op when cached or already downloaded.
    pub fn warm(&self, start_ms: u64) {
        let Some(loader) = self.downloading() else {
            return;
        };
        let tail_ready = self.fetch(loader, self.file_len.saturating_sub(TAIL_BYTES), self.file_len);
        if start_ms == 0 {
            log::debug!("{}: warm tail (ready {tail_ready})", self.track_id);
            return;
        }
        let at = estimated_offset(start_ms, self.bytes_per_second, self.file_len);
        let half = warm_half_window(self.file_len);
        let start_ready = self.fetch(loader, at.saturating_sub(half), at + half);
        log::debug!(
            "{}: warm start={start_ms}ms ~byte {at}/{} ±{half} (ready {start_ready}), tail (ready {tail_ready})",
            self.track_id, self.file_len
        );
    }
}

fn closed() -> CoreError {
    CoreError::other("track stream closed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimated_offset_follows_bitrate_and_skips_header() {
        assert_eq!(estimated_offset(0, 40_000, 10_000_000), SPOTIFY_OGG_HEADER_END);
        assert_eq!(estimated_offset(30_000, 40_000, 10_000_000), SPOTIFY_OGG_HEADER_END + 1_200_000);
    }

    #[test]
    fn estimated_offset_clamps_to_file() {
        assert_eq!(estimated_offset(600_000, 40_000, 5_000_000), 5_000_000);
    }

    #[test]
    fn warm_window_scales_with_file() {
        assert_eq!(warm_half_window(1_000_000), MIN_WARM_HALF_WINDOW);
        assert_eq!(warm_half_window(10_000_000), 500_000);
    }
}
