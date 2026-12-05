//! Volume normalisation ("Normalize volume" in Spotify): ReplayGain-style data from the Spotify
//! Ogg header + the gain math. Kotlin applies the resulting factor to the PCM (Media3 audio
//! processor), because ExoPlayer's volume can't go above 1.0.

use std::io::{Read, Seek, SeekFrom};

/// File offset of the normalisation block inside the 0xa7-byte Spotify header (as librespot's
/// `NormalisationData::parse_from_ogg`): four little-endian f32.
const NORMALISATION_OFFSET: u64 = 144;

/// Gains and peaks from a track's audio file header. Peaks are linear (1.0 = full scale).
#[derive(uniffi::Record, Clone, Copy, Debug, PartialEq)]
pub struct NormalisationData {
    pub track_gain_db: f32,
    pub track_peak: f32,
    pub album_gain_db: f32,
    pub album_peak: f32,
}

/// Target loudness. Spotify's ReplayGain data is referenced to about -14 LUFS (= Normal).
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum NormalisationLevel {
    /// -5 dB: about -19 LUFS.
    Quiet,
    /// 0 dB: about -14 LUFS (librespot's default pregain).
    Normal,
    /// +3 dB: about -11 LUFS; loud masters get clamped to their peak (no limiter).
    Loud,
}

impl NormalisationLevel {
    pub fn pregain_db(self) -> f32 {
        match self {
            NormalisationLevel::Quiet => -5.0,
            NormalisationLevel::Normal => 0.0,
            NormalisationLevel::Loud => 3.0,
        }
    }
}

/// What to apply to one track.
#[derive(uniffi::Record, Clone, Copy, Debug, PartialEq)]
pub struct NormalisationGain {
    /// Linear factor for the PCM samples.
    pub factor: f32,
    /// Gain in dB after clamping (20·log10(factor)).
    pub gain_db: f32,
    /// The wanted gain would clip (factor·peak > 1): lowered to 1/peak.
    pub clamped: bool,
    /// Album gain was used (album context), else track gain.
    pub album: bool,
}

impl NormalisationData {
    /// Parse the 16 bytes at [`NORMALISATION_OFFSET`]. None for non-finite values (garbage).
    pub fn from_bytes(b: [u8; 16]) -> Option<Self> {
        let f = |i: usize| f32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let data = Self {
            track_gain_db: f(0),
            track_peak: f(4),
            album_gain_db: f(8),
            album_peak: f(12),
        };
        let values = [data.track_gain_db, data.track_peak, data.album_gain_db, data.album_peak];
        values.iter().all(|v| v.is_finite()).then_some(data)
    }

    /// Read from the start of the decrypted audio file (header included).
    pub fn read_from<R: Read + Seek>(file: &mut R) -> std::io::Result<Option<Self>> {
        file.seek(SeekFrom::Start(NORMALISATION_OFFSET))?;
        let mut buf = [0u8; 16];
        file.read_exact(&mut buf)?;
        Ok(Self::from_bytes(buf))
    }
}

/// Album gain applies when the track plays as part of its album: the context is an album and
/// the track belongs to it (unknown album id: trust the context). Autoplay/queued items are
/// the caller's call (they aren't part of the context).
#[uniffi::export]
pub fn is_album_context(context_uri: Option<String>, track_album_id: Option<String>) -> bool {
    let Some(album) = context_uri.as_deref().and_then(|c| c.strip_prefix("spotify:album:")) else {
        return false;
    };
    track_album_id.is_none_or(|id| id == album)
}

/// Gain for one track: (track|album) gain + level pregain, clamped so the peak doesn't clip.
#[uniffi::export]
pub fn normalisation_gain(
    data: NormalisationData,
    album: bool,
    level: NormalisationLevel,
) -> NormalisationGain {
    let (gain_db, peak) = if album {
        (data.album_gain_db, data.album_peak)
    } else {
        (data.track_gain_db, data.track_peak)
    };
    let wanted = 10f32.powf((gain_db + level.pregain_db()) / 20.0);
    // Peak 0 or less: no peak info, nothing to clamp against.
    let clamped = peak > 0.0 && wanted * peak > 1.0;
    let factor = if clamped { 1.0 / peak } else { wanted };
    NormalisationGain {
        factor,
        gain_db: 20.0 * factor.log10(),
        clamped,
        album,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn data(track_gain_db: f32, track_peak: f32, album_gain_db: f32, album_peak: f32) -> NormalisationData {
        NormalisationData { track_gain_db, track_peak, album_gain_db, album_peak }
    }

    fn header(values: [f32; 4]) -> Vec<u8> {
        let mut file = vec![0xEEu8; 0xa7 + 32];
        for (i, v) in values.iter().enumerate() {
            let at = NORMALISATION_OFFSET as usize + i * 4;
            file[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        file
    }

    #[test]
    fn parses_header_at_offset_144() {
        let mut file = Cursor::new(header([-6.5, 0.98, -7.25, 1.02]));
        let parsed = NormalisationData::read_from(&mut file).unwrap();
        assert_eq!(parsed, Some(data(-6.5, 0.98, -7.25, 1.02)));
    }

    #[test]
    fn garbage_is_none() {
        let mut file = Cursor::new(header([f32::NAN, 1.0, 0.0, 1.0]));
        assert_eq!(NormalisationData::read_from(&mut file).unwrap(), None);
        let mut inf = Cursor::new(header([0.0, f32::INFINITY, 0.0, 1.0]));
        assert_eq!(NormalisationData::read_from(&mut inf).unwrap(), None);
    }

    #[test]
    fn short_file_is_an_error() {
        let mut file = Cursor::new(vec![0u8; 150]);
        assert!(NormalisationData::read_from(&mut file).is_err());
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    #[test]
    fn album_context_only_for_own_album() {
        let ctx = |s: &str| Some(s.to_string());
        assert!(is_album_context(ctx("spotify:album:abc"), ctx("abc")));
        assert!(is_album_context(ctx("spotify:album:abc"), None));
        assert!(!is_album_context(ctx("spotify:album:abc"), ctx("other")));
        assert!(!is_album_context(ctx("spotify:playlist:abc"), ctx("abc")));
        assert!(!is_album_context(None, ctx("abc")));
    }

    #[test]
    fn normal_uses_track_gain() {
        let g = normalisation_gain(data(-6.0, 0.5, -3.0, 0.5), false, NormalisationLevel::Normal);
        assert!(close(g.factor, 10f32.powf(-6.0 / 20.0)));
        assert!(close(g.gain_db, -6.0));
        assert!(!g.clamped);
        assert!(!g.album);
    }

    #[test]
    fn album_context_uses_album_gain() {
        let g = normalisation_gain(data(-6.0, 0.5, -3.0, 0.5), true, NormalisationLevel::Normal);
        assert!(close(g.gain_db, -3.0));
        assert!(g.album);
    }

    #[test]
    fn levels_add_pregain() {
        let d = data(-8.0, 0.1, -8.0, 0.1);
        let quiet = normalisation_gain(d, false, NormalisationLevel::Quiet);
        let loud = normalisation_gain(d, false, NormalisationLevel::Loud);
        assert!(close(quiet.gain_db, -13.0));
        assert!(close(loud.gain_db, -5.0));
    }

    #[test]
    fn boost_is_clamped_to_peak() {
        // +6 dB wanted (factor ~2), peak 0.8: at most 1/0.8 = 1.25.
        let g = normalisation_gain(data(6.0, 0.8, 0.0, 1.0), false, NormalisationLevel::Normal);
        assert!(g.clamped);
        assert!(close(g.factor, 1.25));
        assert!(g.factor * 0.8 <= 1.0 + 1e-6);
    }

    #[test]
    fn loud_clamps_hot_masters() {
        // Already at full scale: Loud's +3 dB can't be applied.
        let g = normalisation_gain(data(-1.0, 1.0, -1.0, 1.0), false, NormalisationLevel::Loud);
        assert!(g.clamped);
        assert!(close(g.factor, 1.0));
    }

    #[test]
    fn zero_peak_does_not_clamp() {
        let g = normalisation_gain(data(2.0, 0.0, 0.0, 0.0), false, NormalisationLevel::Normal);
        assert!(!g.clamped);
        assert!(close(g.gain_db, 2.0));
    }
}
