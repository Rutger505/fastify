//! fastify-probe: exercise fastify-core against a real account from a workstation.
//!
//!   fastify-probe <data-dir> login     # OAuth; prints the URL, waits on 127.0.0.1:8898
//!   fastify-probe <data-dir> run       # every library call the app makes
//!   fastify-probe <data-dir> raw <path>  # raw spclient GET
//!   fastify-probe <data-dir> topsongs | recent  # made-for-you playlists | recently played playlists/albums/artists (+ headers)
//!   fastify-probe <data-dir> search <query>  # tracks, albums, playlists, artists
//!   fastify-probe <data-dir> artist|album <id>
//!   fastify-probe <data-dir> lyrics <track id>  # provider, sync, first lines with word timings (cache: <data-dir>/lyrics/)
//!   fastify-probe <data-dir> names <user>...  # owner display names (user-profile-view)
//!   fastify-probe <data-dir> plcreate <name> | plrename <playlist> <name> | pladd <playlist> <track> | plrm <playlist> <track> <occurrence> | plrmall <playlist> <track> | plhas <pl1,pl2,..> <track>
//!   fastify-probe <data-dir> req <METHOD> <path> [content-type] [body]  # any spclient call, prints status + body
//!   fastify-probe <data-dir> collab <playlist> | collabset <playlist> on|off | collabinvite <playlist> | collabrm <playlist> <user>  # own playlists only
//!   fastify-probe <data-dir> plremove <playlist id|uri>  # remove from library (= delete own / unfollow); edits the real rootlist!
//!   fastify-probe <data-dir> like|unlike <track> | prefetch <track>
//!   fastify-probe <data-dir> follow|unfollow <artist> | following   # followed artists (collection2 "artist") + batched headers
//!   fastify-probe <data-dir> stream <track> [start ms] [nowarm]  # reads like ExoPlayer's (trimmed) start, timed; then drops the stream and waits for the background download to cache it
//!   fastify-probe <data-dir> save|unsave <album>   # saved albums (collection2 "collection"); edits the real library!
//!   fastify-probe <data-dir> norm <track>...  # normalisation header (cached or streamed) + gains per level
//!   fastify-probe <data-dir> cache [clear|<limit MB>]  # audio cache stats / clear / set limit (probe starts at 512 MB)
//!   fastify-probe <data-dir> target <name> [secs] [track id|uri]  # act as a Connect player, print commands
//!     (PROBE_NO_ACTIVATE=1: refuse loads/resumes, never becomes the active device)
//!   fastify-probe <data-dir> remote <device> <step>...  # the apps' RemoteControl against a second probe's `target`; refuses every other device
//!     (steps: to|here (transfer) pause resume toggle next prev restart back:<n> seek:<ms> by:<ms> shuffle[:on|off] repeat queue:<track> play:<track,..>[:<start>] skip:<i> rm:<i> mv:<from>:<to>[:queue|context|autoplay] vol:<+-%>, joined with + = at once)
//!   fastify-probe <data-dir> jam get|start|preview <invite>|join <invite> [control]|leave <id>|queueonly <id> <bool>|watch [secs]
//!     (start registers a paused Connect device first, like target)
//!   fastify-probe <data-dir> jam status [device] | resolve <method> <token>... | broadcast on|off [device-id name] | accept|reject <username> | rejectall | socialwatch [secs]
//!     (status: broadcast state + tokens, join requests, session; resolve: method MDNS|CONNECT|SOCIAL_RADAR_NEARBY|LINK|LISTENING_ACTIVITY;
//!      broadcast/accept/reject change the real account: ask first)
//!   fastify-probe <data-dir> cast <host> <port> <name> [group] [takeover]  # start Spotify on a Chromecast + log it in -> Connect device id (another account on it: stops unless takeover)
//!   fastify-probe <data-dir> device-auth <clientId> <deviceId>  # Cast token step only; reply with the token redacted
//!   fastify-probe <data-dir> shazam <file.s16>  # raw 16 kHz mono s16le, e.g. ffmpeg -i x.mp3 -ss 60 -t 12 -ac 1 -ar 16000 -f s16le x.s16
//!
//! The OAuth redirect goes to 127.0.0.1:8898 on this machine. When logging in from another
//! device, copy the failed redirect URL and replay it here: `curl '<url>'`.

use std::sync::Arc;
use std::time::Instant;

use fastify_core::FastifyCore;
use fastify_core::playback::rules::{track_id, track_uri};
use librespot_oauth::OAuthClientBuilder;

const CLIENT_ID: &str = "65b708073fc0480ea92a077233ca87bd";
const REDIRECT: &str = "http://127.0.0.1:8898/login";

#[tokio::main]
async fn main() {
    env_logger::Builder::new().parse_filters(&std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into())).init();
    let args: Vec<String> = std::env::args().collect();
    let (Some(dir), Some(cmd)) = (args.get(1), args.get(2)) else {
        eprintln!("usage: fastify-probe <data-dir> login|run|raw <path>");
        std::process::exit(2);
    };
    let core =
        FastifyCore::new(dir.clone(), format!("{dir}/cache"), 512 * 1024 * 1024).expect("core");
    match cmd.as_str() {
        "login" => login(core).await,
        "connect" => {
            // Print the Connect cluster for <secs> seconds (default 20).
            let secs: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(20);
            let end = Instant::now() + std::time::Duration::from_secs(secs);
            let mut v = 0;
            while Instant::now() < end {
                match core.clone().connect_watch(v).await {
                    Ok(s) => {
                        v = s.version;
                        println!("v{} ready={} err={:?} active={:?} playing={} pos={}/{} shuffle={} repeat={}/{} ctx={:?} rev={}",
                            s.version, s.ready, s.error, s.active_device_id, s.is_playing, s.position_ms, s.duration_ms,
                            s.shuffle, s.repeat_context, s.repeat_track, s.context_uri, s.queue_revision);
                        for d in &s.devices { println!("  device {} {:?} {} vol={} can_play={}", d.id, d.name, d.kind, d.volume, d.can_play); }
                        println!("  track {:?}", s.track);
                        println!("  prev {} next {}: {:?}", s.prev_tracks.len(), s.next_tracks.len(), s.next_tracks.iter().take(4).collect::<Vec<_>>());
                    }
                    Err(e) => { println!("ERR {e}"); break; }
                }
            }
        }
        "cmd" => {
            // cmd <device> pause|resume|next|prev|seek <ms>|shuffle <bool>|queue <track>|qset <track>|play <ctx|-> <track,...> <i>|volume <0..65535>|transfer <to>
            use fastify_core::RemoteCommand as C;
            let dev = args[3].clone();
            let a = |i: usize| args.get(i).cloned().unwrap_or_default();
            let res = if args[4] == "transfer" {
                core.clone().connect_transfer(dev, a(5)).await
            } else {
                let c = match args[4].as_str() {
                    "pause" => C::Pause,
                    "resume" => C::Resume,
                    "next" => C::SkipNext,
                    "prev" => C::SkipPrev,
                    "seek" => C::SeekTo { position_ms: a(5).parse().unwrap() },
                    "shuffle" => C::SetShuffle { on: a(5) == "true" },
                    "repeat" => C::SetRepeat { context: a(5) == "true", track: a(6) == "true" },
                    "queue" => C::AddToQueue { track_id: a(5) },
                    "play" => C::Play {
                        context_uri: Some(a(5)).filter(|s| s != "-"),
                        track_ids: a(6).split(',').map(String::from).collect(),
                        start_index: a(7).parse().unwrap_or(0),
                        position_ms: a(8).parse().unwrap_or(0),
                        shuffle: None,
                    },
                    "volume" => C::Volume { volume: a(5).parse().unwrap() },
                    // Like a Jam guest's "add to queue": set_queue with a new track (no uid) first.
                    "qset" => {
                        let mut s = core.clone().connect_watch(0).await.expect("watch");
                        for _ in 0..10 {
                            if s.ready { break; }
                            s = core.clone().connect_watch(s.version).await.expect("watch");
                        }
                        let mut next = vec![fastify_core::RemoteTrack { uri: valid_track_uri(&a(5)), uid: String::new(), provider: "queue".into(), ..Default::default() }];
                        // Not the active device: the cluster's queue isn't its own, send just the new track.
                        if s.active_device_id.as_deref() != Some(dev.as_str()) {
                            C::SetQueue { next, prev: Vec::new(), revision: String::new() }
                        } else {
                            next.extend(s.next_tracks);
                            C::SetQueue { next, prev: s.prev_tracks, revision: s.queue_revision }
                        }
                    }
                    other => panic!("unknown cmd {other}"),
                };
                // Commands need a registered connection: start the observer first.
                let _ = core.clone().connect_watch(0).await;
                core.clone().connect_command(dev, c).await
            };
            println!("{:?}", res.map_err(|e| e.to_string()));
        }
        "target" => {
            let name = args.get(3).cloned().unwrap_or_else(|| "Fastify probe".into());
            let secs: u64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(60);
            let track = args.get(5).map(|t| track_id(&valid_track_uri(t)).to_owned());
            target(core, name, secs, track).await
        }
        "remote" => remote(core, args[3].clone(), &args[4..]).await,
        "run" => run(core).await,
        "jam" => jam(core, &args[3..]).await,
        "meta" => {
            // meta track|album|artist <base62 id>: raw /metadata/4 protobuf as JSON (files, dates, label, restrictions).
            use protobuf::Message;
            let (kind, id) = (args[3].as_str(), args[4].as_str());
            const B62: &str = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
            let n = id.chars().fold(0u128, |n, c| n * 62 + B62.find(c).expect("base62") as u128);
            let bytes = core.clone().spclient_get(format!("/metadata/4/{kind}/{n:032x}")).await.expect("metadata");
            let json = match kind {
                "track" => protobuf_json_mapping::print_to_string(&librespot_protocol::metadata::Track::parse_from_bytes(&bytes).expect("parse")),
                "album" => protobuf_json_mapping::print_to_string(&librespot_protocol::metadata::Album::parse_from_bytes(&bytes).expect("parse")),
                "artist" => protobuf_json_mapping::print_to_string(&librespot_protocol::metadata::Artist::parse_from_bytes(&bytes).expect("parse")),
                other => panic!("unknown kind {other}"),
            };
            println!("{}", json.expect("json"));
        }
        "cast" => {
            // Start Spotify on a Chromecast and log it in (real device on this LAN only).
            let port = args[4].parse().expect("port");
            let group = args[6..].iter().any(|a| a == "group");
            let take_over = args[6..].iter().any(|a| a == "takeover");
            match core.clone().cast_connect(args[3].clone(), port, args[5].clone(), group, take_over).await {
                Ok(l) if l.in_use_by.is_some() => println!("in use by {} (add takeover to log in anyway)", l.in_use_by.unwrap()),
                Ok(l) => println!("Connect device id {}", l.device_id),
                Err(e) => println!("ERR {e}"),
            }
        }
        "device-auth" => match core.clone().debug_cast_device_auth(args[3].clone(), args[4].clone()).await {
            Ok(j) => println!("{j}"),
            Err(e) => println!("ERR {e}"),
        },
        "files" => match core.clone().debug_track_files(args[3].clone()).await {
            Ok(lines) => for l in lines { println!("{l}") },
            Err(e) => println!("ERR {e}"),
        },
        "pf" => match core.clone().debug_pathfinder(args[3].clone(), args.get(4).cloned().unwrap_or("{}".into())).await {
            Ok(j) => println!("{j}"),
            Err(e) => println!("ERR {e}"),
        },
        "search" => {
            let q = args[3].clone();
            match core.clone().search_tracks(q.clone()).await {
                Ok(t) => for t in t.iter().take(8) { println!("track {} {} - {} ({} ms)", t.id, t.title, t.artists, t.duration_ms) },
                Err(e) => println!("ERR tracks: {e}"),
            }
            match core.clone().search_catalog(q).await {
                Ok(r) => {
                    for a in r.albums { println!("album {} {} - {} [{} {:?}] {:?}", a.id, a.name, a.artists, a.album_type, a.year, a.image_url) }
                    for p in r.playlists { println!("playlist {} {} by {} {:?}", p.id, p.name, p.owner, p.image_url) }
                    for a in r.artists { println!("artist {} {} {:?}", a.id, a.name, a.image_url) }
                }
                Err(e) => println!("ERR {e}"),
            }
        }
        "topsongs" => match core.clone().made_for_you().await {
            Ok(l) => for p in l { println!("{} {} by {} {:?}", p.id, p.name, p.owner, p.image_url) },
            Err(e) => println!("ERR {e}"),
        },
        "recent" => match core.clone().recently_played().await {
            Ok(l) => {
                let playlists: Vec<String> = l.iter().filter(|c| c.kind == "playlist").map(|c| c.id.clone()).collect();
                let albums: Vec<String> = l.iter().filter(|c| c.kind == "album").map(|c| c.id.clone()).collect();
                for c in &l { println!("{} {} {}", c.last_played_ms, c.kind, c.id) }
                match core.clone().playlist_infos(playlists).await {
                    Ok(ps) => for p in ps { println!("playlist {} {} by {} ({}) {} songs {:?}", p.id, p.name, p.owner_name, p.owner, p.length, p.image_url) },
                    Err(e) => println!("ERR playlists {e}"),
                }
                match core.clone().albums(albums).await {
                    Ok(a) => for a in a { println!("album {} {} - {}", a.id, a.name, a.artists) },
                    Err(e) => println!("ERR albums {e}"),
                }
                let artists: Vec<String> = l.iter().filter(|c| c.kind == "artist").map(|c| c.id.clone()).collect();
                match core.clone().artists(artists).await {
                    Ok(a) => for a in a { println!("artist {} {} {:?}", a.id, a.name, a.image_url) },
                    Err(e) => println!("ERR artists {e}"),
                }
            }
            Err(e) => println!("ERR {e}"),
        },
        "names" => match core.clone().display_names(args[3..].to_vec()).await {
            Ok(m) => for u in &args[3..] { println!("{u} -> {:?}", m.get(u)) },
            Err(e) => println!("ERR {e}"),
        },
        "raw" => {
            let path = args.get(3).expect("path");
            match core.clone().spclient_get(path.clone()).await {
                Ok(b) => println!("{} bytes\n{}", b.len(), String::from_utf8_lossy(&b)),
                Err(e) => println!("ERR {e}"),
            }
        }
        "artist" => {
            let id = args.get(3).expect("artist id").clone();
            match core.clone().artist(id).await {
                Ok(a) => {
                    println!("{} img={:?} header={:?} gallery={} followed={:?}", a.name, a.image_url, a.header_image_url, a.gallery.len(), a.followed);
                    println!("related ({}): {:?}", a.related.len(), a.related.iter().take(6).map(|r| format!("{} {} img={}", r.id, r.name, r.image_url.is_some())).collect::<Vec<_>>());
                    println!("bio: {:?}", a.biography.map(|b| b.chars().take(120).collect::<String>()));
                    println!("monthly={:?} followers={:?} cities={:?}", a.monthly_listeners, a.followers, a.top_cities.iter().map(|c| format!("{} {} {}", c.city, c.country, c.listeners)).collect::<Vec<_>>());
                    println!("top: {}", tracks(&a.top_tracks));
                    println!("top ids: {}", a.top_tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>().join(" "));
                    for (name, list) in [("albums", &a.albums), ("singles", &a.singles), ("compilations", &a.compilations), ("appears_on", &a.appears_on)] {
                        println!("{name} ({}): {:?}", list.len(), list.iter().take(5).map(|x| format!("{} [{} {:?}]", x.name, x.album_type, x.year)).collect::<Vec<_>>());
                    }
                }
                Err(e) => println!("ERR {e}"),
            }
        }
        "album" => match core.clone().album(args.get(3).expect("album id").clone()).await {
            Ok(a) => println!("{} by {:?} {:?} {}: {}", a.album.name, a.album.artist_refs.iter().map(|r| (&r.name, &r.id)).collect::<Vec<_>>(), a.album.year, a.album.album_type, tracks(&a.tracks)),
            Err(e) => println!("ERR {e}"),
        },
        "lyrics" => {
            let t = Instant::now();
            match core.clone().lyrics(args.get(3).expect("track id").clone()).await {
                Ok(Some(l)) => {
                    let timed = l.lines.iter().filter(|x| !x.word_timings.is_empty()).count();
                    println!(
                        "source={:?} sync={:?} provider={} lines={} word-timed lines={timed} ({} ms)",
                        l.source, l.sync, l.provider, l.lines.len(), t.elapsed().as_millis()
                    );
                    for x in l.lines.iter().take(4) {
                        let end = x.end_ms.map(|e| e.to_string()).unwrap_or_else(|| "?".into());
                        println!("  [{}-{end}] {}", x.start_ms, x.words);
                        for w in &x.word_timings {
                            println!("      {:>7}-{:<7} {:?}", w.start_ms, w.end_ms, w.text);
                        }
                    }
                }
                Ok(None) => println!("no lyrics ({} ms)", t.elapsed().as_millis()),
                Err(e) => println!("ERR {e}"),
            }
        }
        "plcreate" => println!("{:?}", core.clone().playlist_create(args[3].clone()).await.map_err(|e| e.to_string())),
        "plrename" => println!("{:?}", core.clone().playlist_rename(args[3].clone(), args[4].clone()).await.map_err(|e| e.to_string())),
        "pladd" => println!("{:?}", core.clone().playlist_add(args[3].clone(), vec![args[4].clone()]).await.map_err(|e| e.to_string())),
        "plrmall" => println!("{:?}", core.clone().playlist_remove_all(args[3].clone(), args[4].clone()).await.map_err(|e| e.to_string())),
        "plhas" => println!("{:?}", core.clone().playlists_containing(args[3].split(',').map(String::from).collect(), args[4].clone()).await.map_err(|e| e.to_string())),
        "plrm" => println!("{:?}", core.clone().playlist_remove(args[3].clone(), args[4].clone(), args[5].parse().unwrap()).await.map_err(|e| e.to_string())),
        "req" => match core.clone().debug_spclient(args[3].clone(), args[4].clone(), args.get(5).cloned(), args.get(6).cloned().unwrap_or_default().into_bytes()).await {
            Ok(r) => println!("{}\n{}", r.status, String::from_utf8_lossy(&r.body)),
            Err(e) => println!("ERR {e}"),
        },
        "collab" => println!("{:#?}", core.clone().playlist_collaborators(args[3].clone()).await.map_err(|e| e.to_string())),
        "collabset" => println!("{:?}", core.clone().playlist_set_collaborative(args[3].clone(), args[4] == "on").await.map_err(|e| e.to_string())),
        "collabinvite" => println!("{:?}", core.clone().playlist_invite_link(args[3].clone()).await.map_err(|e| e.to_string())),
        "collabrm" => println!("{:?}", core.clone().playlist_remove_collaborator(args[3].clone(), args[4].clone()).await.map_err(|e| e.to_string())),
        "plremove" => {
            let id = args[3].trim_start_matches("spotify:playlist:").to_owned();
            println!("own={:?}", core.clone().remove_from_library(id).await.map_err(|e| e.to_string()));
        }
        "follow" | "unfollow" => {
            let id = args[3].clone();
            let r = if cmd == "follow" { core.clone().follow_artist(id).await } else { core.clone().unfollow_artist(id).await };
            println!("{:?}", r.map_err(|e| e.to_string()));
        }
        "save" | "unsave" => {
            let id = args[3].clone();
            println!("{:?}", core.clone().set_album_saved(id, cmd == "save").await.map_err(|e| e.to_string()));
        }
        "following" => match core.clone().followed_artist_ids().await {
            Ok(ids) => {
                println!("{} followed: {}", ids.len(), ids.join(" "));
                match core.clone().artists(ids).await {
                    Ok(l) => for a in l { println!("artist {} {} {:?}", a.id, a.name, a.image_url) },
                    Err(e) => println!("ERR artists {e}"),
                }
            }
            Err(e) => println!("ERR {e}"),
        },
        "like" | "unlike" => println!("{:?}", core.clone().set_liked(vec![args[3].clone()], cmd == "like").await.map_err(|e| e.to_string())),
        "prefetch" => {
            let t = Instant::now();
            let r = core.clone().prefetch(args[3].clone()).await.map_err(|e| e.to_string());
            println!("{r:?} in {} ms; cached={} {:?}", t.elapsed().as_millis(), core.is_track_cached(args[3].clone()), core.audio_cache_stats());
        }
        "stream" => {
            let id = args[3].clone();
            let start_ms: u64 = args.get(4).map_or(0, |s| s.parse().expect("start ms"));
            let warm = args.get(5).map(String::as_str) != Some("nowarm");
            let c = core.clone();
            let id2 = id.clone();
            tokio::task::spawn_blocking(move || {
                let t = Instant::now();
                let s = c.open_track(id2).expect("open");
                println!("open in {} ms, cached={} length={}", t.elapsed().as_millis(), s.is_cached(), s.length());
                if warm {
                    s.warm(start_ms);
                }
                let len = s.length();
                // 320 kbps ≈ 40 bytes/ms; ExoPlayer: header, last page, then seek reads around the start.
                let at = (start_ms * 40).min(len.saturating_sub(1));
                let mut reads = vec![("header", 0), ("tail", len.saturating_sub(65_536))];
                if start_ms > 0 {
                    reads.extend([("seek -", at.saturating_sub(100_000)), ("seek ~", at), ("seek +", (at + 100_000).min(len - 1))]);
                }
                let total = Instant::now();
                for (what, offset) in reads {
                    let t = Instant::now();
                    let n = s.read(offset, 32 * 1024).expect("read").len();
                    println!("  {what:<7} @{offset:>9}: {n} bytes in {} ms", t.elapsed().as_millis());
                }
                println!("start reads done in {} ms (warm {warm})", total.elapsed().as_millis());
            })
            .await
            .expect("join");
            let t = Instant::now();
            while !core.is_track_cached(id.clone()) && t.elapsed() < std::time::Duration::from_secs(90) {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            println!("cached={} after drop ({} ms)", core.is_track_cached(id.clone()), t.elapsed().as_millis());
        }
        "norm" => for id in &args[3..] {
            let cached = core.is_track_cached(id.clone());
            let c = core.clone();
            let id2 = id.clone();
            let r = tokio::task::spawn_blocking(move || c.open_track(id2).and_then(|s| s.normalisation()))
                .await
                .expect("join");
            match r {
                Ok(Some(d)) => {
                    let g = |album, level| fastify_core::normalisation_gain(d, album, level);
                    use fastify_core::NormalisationLevel::*;
                    println!(
                        "{id} cached={cached} {d:?}\n  track: quiet {:?}\n         normal {:?}\n         loud {:?}\n  album normal {:?}",
                        g(false, Quiet), g(false, Normal), g(false, Loud), g(true, Normal),
                    );
                }
                Ok(None) => println!("{id} cached={cached} header values not finite"),
                Err(e) => println!("{id} ERR {e}"),
            }
        },
        "cache" => match args.get(3).map(String::as_str) {
            None => println!("{:?}", core.audio_cache_stats()),
            Some("clear") => println!("{:?}", core.clear_audio_cache().map_err(|e| e.to_string())),
            Some(mb) => println!("{:?}", core.set_audio_cache_limit(mb.parse::<u64>().expect("limit in MB") << 20).map_err(|e| e.to_string())),
        },
        "new" => {
            let t = Instant::now();
            match core.clone().new_releases(60).await {
                Ok(a) => { println!("{} releases in {} ms", a.len(), t.elapsed().as_millis()); for x in a.iter().take(15) { println!("{:?} {} - {} [{}]", x.release_date, x.name, x.artists, x.album_type) } }
                Err(e) => println!("ERR {e}"),
            }
        }
        "isliked" => match core.clone().liked_tracks().await {
            Ok(t) => println!("liked={} (total {})", t.iter().any(|x| x.id == args[3]), t.len()),
            Err(e) => println!("ERR {e}"),
        },
        "playlists" => match core.clone().playlists().await {
            Ok(p) => for x in p { println!("{} {} owner={} name={:?} len={} collab={}", x.id, x.name, x.owner, x.owner_name, x.length, x.collaborative) },
            Err(e) => println!("ERR {e}"),
        },
        "pltracks" => match core.clone().playlist_tracks(args[3].clone()).await {
            Ok(t) => for x in t { println!("{} {} - {} album={:?} artists={:?}", x.id, x.title, x.artists, x.album_id, x.artist_refs.iter().map(|r| &r.id).collect::<Vec<_>>()) },
            Err(e) => println!("ERR {e}"),
        },
        "autoplay" => {
            let recent: Vec<String> = args[4..].to_vec();
            match core.clone().autoplay(args[3].clone(), recent).await {
                Ok(t) => {
                    println!("{} tracks", t.len());
                    for x in t { println!("{} {} - {}", x.id, x.title, x.artists) }
                }
                Err(e) => println!("ERR {e}"),
            }
        }
        "shazam" => {
            let raw = std::fs::read(&args[3]).expect("pcm file");
            let pcm: Vec<i16> = raw.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
            match core.clone().shazam(pcm).await {
                Ok(m) => println!("{m:?}"),
                Err(e) => println!("ERR {e}"),
            }
        }
        _ => eprintln!("unknown command {cmd}"),
    }
}

async fn login(core: Arc<FastifyCore>) {
    let client = OAuthClientBuilder::new(CLIENT_ID, REDIRECT, vec!["streaming"])
        .with_custom_message("<h1>Fastify probe logged in</h1>")
        .build()
        .expect("oauth client");
    let token = client.get_access_token_async().await.expect("oauth");
    let user = core
        .login(token.access_token)
        .await
        .expect("librespot login");
    println!("LOGGED IN as {user}");
}

async fn run(core: Arc<FastifyCore>) {
    macro_rules! step {
        ($name:expr, $e:expr, $fmt:expr) => {{
            let t = Instant::now();
            let r = $e.await;
            let ms = t.elapsed().as_millis();
            match &r {
                Ok(v) => println!("OK   {} ({ms} ms): {}", $name, $fmt(v)),
                Err(e) => println!("FAIL {} ({ms} ms): {e}", $name),
            }
            r.ok()
        }};
    }
    let user = step!("session", core.clone().username(), |u: &String| u.clone());
    let lists = step!("playlists", core.clone().playlists(), |p: &Vec<
        fastify_core::PlaylistInfo,
    >| format!(
        "{} e.g. {:?}",
        p.len(),
        p.iter()
            .take(5)
            .map(|x| (&x.name, x.length, x.image_url.is_some()))
            .collect::<Vec<_>>()
    ));
    let own = lists.as_ref().and_then(|l| l.iter().find(|p| Some(&p.owner) == user.as_ref()).cloned());
    if let Some(pl) = own {
        step!(format!("collaborators '{}'", pl.name), core.clone().playlist_collaborators(pl.id.clone()), |c: &fastify_core::PlaylistCollab| format!(
            "collaborative={} members={:?}",
            c.collaborative,
            c.members.iter().map(|m| (&m.username, &m.permission_level)).collect::<Vec<_>>()
        ));
    }
    if let Some(pl) = lists.and_then(|l| l.into_iter().find(|p| p.length > 0)) {
        step!(
            format!("playlist '{}'", pl.name),
            core.clone().playlist_tracks(pl.id.clone()),
            tracks
        );
    }
    step!("liked", core.clone().liked_tracks(), tracks);
    let albums = step!("albums", core.clone().saved_albums(), |a: &Vec<
        fastify_core::AlbumInfo,
    >| format!(
        "{} e.g. {:?}",
        a.len(),
        a.iter().take(3).map(|x| &x.name).collect::<Vec<_>>()
    ));
    if let Some(al) = albums.and_then(|a| a.into_iter().next()) {
        step!(
            format!("album '{}'", al.name),
            core.clone().album_tracks(al.id.clone()),
            tracks
        );
    }
    step!(
        "search",
        core.clone().search_tracks("daft punk".into()),
        tracks
    );
}

fn tracks(t: &Vec<fastify_core::TrackInfo>) -> String {
    format!(
        "{} e.g. {:?}",
        t.len(),
        t.iter()
            .take(3)
            .map(|x| format!(
                "{} - {} ({}ms, img={})",
                x.title,
                x.artists,
                x.duration_ms,
                x.image_url.is_some()
            ))
            .collect::<Vec<_>>()
    )
}


/// Bare id or uri → `spotify:track:<id>`; exits on anything else, a malformed uri must never reach the cluster (fastify#24).
fn valid_track_uri(id_or_uri: &str) -> String {
    track_uri(id_or_uri).unwrap_or_else(|| {
        eprintln!("invalid track id or uri: {id_or_uri:?}");
        std::process::exit(2)
    })
}

/// Simulated Connect player: registers as a device, applies commands to a fake queue, publishes
/// the state back. With a track it loads it (paused) and becomes the active device right away.
async fn target(core: Arc<FastifyCore>, name: String, secs: u64, track: Option<String>) {
    use fastify_core::{ConnectRequest as R, LocalPlayer, RemoteTrack};
    let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let rt = |id: &str, i: usize, provider: &str| RemoteTrack { uri: track_uri(id).unwrap_or_default(), uid: format!("fy{i}"), provider: provider.into(), ..Default::default() };
    // queue (id, provider), index, playing, position at time
    let mut queue: Vec<(String, String)> = Vec::new();
    let mut index = 0usize;
    let mut playing = false;
    let (mut pos, mut at) = (0u64, now());
    let mut shuffle = false;
    let mut repeat = (false, false);
    let mut ctx: Option<String> = None;
    let mut volume = 40000u32;
    let state = |queue: &Vec<(String, String)>, index: usize, playing: bool, pos: u64, at: u64, shuffle: bool, repeat: (bool, bool), ctx: &Option<String>, volume: u32| LocalPlayer {
        name: name.clone(),
        track: queue.get(index).map(|(id, p)| rt(id, index, p)),
        is_playing: playing,
        is_buffering: false,
        position_ms: pos,
        position_at_ms: at,
        duration_ms: 200_000,
        shuffle,
        repeat_context: repeat.0,
        repeat_track: repeat.1,
        context_uri: ctx.clone(),
        prev_tracks: queue.iter().enumerate().take(index).map(|(i, (id, p))| rt(id, i, p)).collect(),
        next_tracks: queue.iter().enumerate().skip(index + 1).map(|(i, (id, p))| rt(id, i, p)).collect(),
        volume,
    };
    if let Some(t) = &track {
        queue.push((t.clone(), "context".into()));
    }
    core.connect_set_player(Some(state(&queue, index, playing, pos, at, shuffle, repeat, &ctx, volume)));
    println!("device id {}", core.connect_device_id());
    let watcher = {
        let core = core.clone();
        tokio::spawn(async move {
            let mut v = 0;
            loop {
                let Ok(s) = core.clone().connect_watch(v).await else { break };
                if s.version != v {
                    v = s.version;
                    println!("  cluster: active={:?} devices={:?}", s.active_device_id, s.devices.iter().map(|d| (&d.name, d.can_play)).collect::<Vec<_>>());
                }
            }
        })
    };
    if track.is_some() {
        // After registering: a paused player gives up activity when (re)registering.
        let core = core.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(4)).await;
            core.connect_activate();
        });
    }
    let end = Instant::now() + std::time::Duration::from_secs(secs);
    while Instant::now() < end {
        let req = match core.clone().connect_next_request().await {
            Ok(Some(r)) => r,
            Ok(None) => continue,
            Err(e) => { println!("ERR {e}"); break; }
        };
        let cur = |pos: u64, at: u64, playing: bool| if playing { pos + (now() - at) } else { pos };
        match &req.command {
            R::Load { tracks, start_index, position_ms, paused, context_uri, shuffle: sh, repeat_context, repeat_track, queued, queued_meta } => {
                println!("LOAD {} tracks ({} stubs) start={start_index} pos={position_ms} paused={paused} ctx={context_uri:?} shuffle={sh:?} repeat={repeat_context:?}/{repeat_track:?} queued={}", tracks.len(), tracks.iter().filter(|t| t.title.is_empty()).count(), queued.len());
                for t in tracks.iter().skip((*start_index).max(0) as usize).take(3) { println!("    {} - {} ({})", t.title, t.artists, t.id) }
                index = (*start_index).max(0) as usize;
                queue = tracks.iter().map(|t| (t.id.clone(), "context".to_string())).collect();
                for (i, q) in queued.iter().enumerate() { queue.insert(index + 1 + i, (q.id.clone(), "queue".into())) }
                for m in queued_meta { println!("    queued {} added_by={:?} metadata={:?}", m.uri, m.added_by, m.metadata) }
                playing = !paused; pos = *position_ms; at = now();
                shuffle = sh.unwrap_or(shuffle);
                repeat = (repeat_context.unwrap_or(repeat.0), repeat_track.unwrap_or(repeat.1));
                ctx = context_uri.clone();
            }
            R::Pause => { pos = cur(pos, at, playing); at = now(); playing = false; println!("PAUSE at {pos}") }
            R::Resume => { at = now(); playing = true; println!("RESUME") }
            R::SeekTo { position_ms } => { pos = *position_ms; at = now(); println!("SEEK {position_ms}") }
            R::SkipNext { track } => {
                let to = track.as_ref().and_then(|t| (index + 1..queue.len()).find(|&i| format!("fy{i}") == t.uid || queue[i].0 == t.uri.trim_start_matches("spotify:track:")));
                index = to.unwrap_or(index + 1).min(queue.len().saturating_sub(1)); pos = 0; at = now();
                println!("NEXT -> {index} {:?}", queue.get(index));
            }
            R::SkipPrev => { index = index.saturating_sub(1); pos = 0; at = now(); println!("PREV -> {index}") }
            R::SetOptions { shuffle: s, repeat_context, repeat_track } => {
                shuffle = s.unwrap_or(shuffle);
                repeat = (repeat_context.unwrap_or(repeat.0), repeat_track.unwrap_or(repeat.1));
                println!("OPTIONS shuffle={shuffle} repeat={repeat:?}");
            }
            R::AddToQueue { track, meta } => {
                let mut at_i = index + 1;
                while at_i < queue.len() && queue[at_i].1 == "queue" { at_i += 1 }
                queue.insert(at_i, (track.id.clone(), "queue".into()));
                println!("QUEUE {} - {} added_by={:?} metadata={:?}", track.title, track.artists, meta.added_by, meta.metadata);
            }
            R::SetQueue { next, added } => {
                for t in added { println!("SET_QUEUE adds {} - {}", t.title, t.artists); }
                let keep: Vec<&str> = next.iter().map(|t| t.uid.as_str()).collect();
                let before = queue.len();
                queue = queue.iter().enumerate().filter(|(i, _)| *i <= index || keep.contains(&format!("fy{i}").as_str())).map(|(_, q)| q.clone()).collect();
                println!("SET_QUEUE {} -> {} items", before, queue.len());
            }
            R::Volume { volume: v } => { volume = *v; println!("VOLUME {v}") }
            R::Deactivated => { pos = cur(pos, at, playing); at = now(); playing = false; println!("DEACTIVATED by {}", req.from_device_id) }
            R::Metadata { tracks, missing } => {
                queue.retain(|(id, _)| !missing.contains(id));
                println!("METADATA {} tracks, {} missing", tracks.len(), missing.len());
            }
        }
        // State first: the reply can make us active, which PUTs the state right away.
        core.connect_set_player(Some(state(&queue, index, playing, pos, at, shuffle, repeat, &ctx, volume)));
        // PROBE_NO_ACTIVATE=1: fail loads/resumes so the probe never takes playback over (test
        // while another device plays without stopping it).
        let refuse = std::env::var("PROBE_NO_ACTIVATE").is_ok_and(|v| v == "1")
            && matches!(req.command, R::Load { .. } | R::Resume);
        core.connect_reply(req.id, !refuse, if refuse { "PROBE_NO_ACTIVATE".into() } else { String::new() });
    }
    watcher.abort();
    core.connect_set_player(None);
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
}

async fn remote(core: Arc<FastifyCore>, device: String, steps: &[String]) {
    use fastify_core::TrackInfo;
    use fastify_core::playback::{remote::{LocalPlay, RemoteAction as A}, remote_control::RemoteControl};
    let secs = |s: u64| std::time::Duration::from_secs(s);
    let info = |id: &str| TrackInfo {
        id: track_id(&valid_track_uri(id)).to_owned(), title: id.into(), artists: String::new(), album: String::new(),
        image_url: None, duration_ms: 200_000, artist_refs: vec![], album_id: None,
    };
    // Also a player, for transfers to and from here.
    let player = tokio::spawn(target(core.clone(), "Fastify probe remote".into(), 600, None));
    let control = RemoteControl::limited_to(core, "this probe", device.clone());
    control.set_local(LocalPlay { listed: true, ..Default::default() });
    let (c, w) = (control.clone(), control.clone());
    let sender = tokio::spawn(async move { while c.clone().run().await.is_ok() {} });
    let watcher = tokio::spawn(async move { while w.clone().watch().await.is_ok() {} });
    let show = |what: &str| {
        let v = control.view();
        let s = v.state.unwrap_or_default();
        println!("{what}: v{} target={:?} switching={:?} error={:?} active={:?} me={} playing={} pos={} shuffle={} repeat={}/{} track={:?} prev={} next={:?}",
            s.version, v.target, v.switching.map(|s| s.name), v.error, s.active_device_id, s.active_is_me, s.is_playing, control.position(),
            s.shuffle, s.repeat_context, s.repeat_track, s.track.as_ref().map(|t| track_id(&t.uri)), s.prev_tracks.len(),
            s.next_tracks.iter().take(4).map(|t| track_id(&t.uri)).collect::<Vec<_>>());
    };
    tokio::time::sleep(secs(6)).await;
    show("START");
    for step in steps {
        for one in step.split('+') {
            let mut p = one.split(':');
            let (name, arg, arg2) = (p.next().unwrap_or_default(), p.next().unwrap_or_default(), p.next());
            let action = match name {
                "to" | "here" => {
                    control.transfer((name == "to").then(|| device.clone()));
                    continue;
                }
                "pause" => A::Pause,
                "resume" => A::Resume,
                "toggle" => A::PlayPause,
                "next" => A::Next,
                "prev" => A::Previous,
                "restart" => A::RestartOrPrevious,
                "back" => A::SkipBack { count: arg.parse().expect("count") },
                "seek" => A::SeekTo { position_ms: arg.parse().expect("ms") },
                "by" => A::SeekBy { ms: arg.parse().expect("ms") },
                "shuffle" if arg.is_empty() => A::ToggleShuffle,
                "shuffle" => A::SetShuffle { on: arg == "on" },
                "repeat" => A::CycleRepeat,
                "queue" => A::Queue { track: info(arg) },
                "play" => A::Play { context_uri: None, tracks: arg.split(',').map(info).collect(), start: arg2.map(|i| i.parse().expect("start")), shuffle: None },
                "skip" => A::SkipTo { index: arg.parse().expect("index") },
                "rm" => A::Remove { index: arg.parse().expect("index") },
                "mv" => {
                    let (to, section) = arg2.expect("mv:<from>:<to>[:<section>]").parse().map(|to| (to, p.next().unwrap_or("context"))).expect("to");
                    A::Move { from: arg.parse().expect("from"), to, origin: fastify_core::playback::rules::Origin::of_provider(section) }
                }
                "vol" => A::VolumeBy { percent: arg.parse().expect("percent") },
                other => { eprintln!("unknown step {other}"); std::process::exit(2) }
            };
            control.command(action, "probe".into());
        }
        show(&format!("{step} (at once)"));
        tokio::time::sleep(secs(if step == "to" || step == "here" { 6 } else { 3 })).await;
        show(&format!("{step} (cluster)"));
        control.set_local(LocalPlay { listed: true, has_track: control.view().state.is_some_and(|s| s.active_is_me), playing: false });
    }
    for t in [player, sender, watcher] { t.abort(); }
}

async fn jam(core: Arc<FastifyCore>, args: &[String]) {
    let a = |i: usize| args.get(i).cloned().unwrap_or_default();
    match a(0).as_str() {
        "get" => println!("{:#?}", core.clone().jam_get().await),
        "start" => {
            core.connect_set_player(Some(fastify_core::LocalPlayer {
                name: "Fastify probe".into(), track: None, is_playing: false, is_buffering: false,
                position_ms: 0, position_at_ms: 0, duration_ms: 0, shuffle: false, repeat_context: false,
                repeat_track: false, context_uri: None, prev_tracks: vec![], next_tracks: vec![], volume: 40000,
            }));
            println!("device id {}", core.connect_device_id());
            tokio::time::sleep(std::time::Duration::from_secs(4)).await;
            println!("{:#?}", core.clone().jam_start().await);
        }
        "preview" => println!("{:#?}", core.clone().jam_preview(a(1)).await),
        "join" => println!("{:#?}", core.clone().jam_join(a(1), a(2) != "control").await),
        "leave" => println!("{:?}", core.clone().jam_leave(a(1)).await),
        "queueonly" => println!("{:?}", core.clone().jam_set_queue_only(a(1), a(2) == "true").await),
        "watch" => {
            let end = Instant::now() + std::time::Duration::from_secs(a(1).parse().unwrap_or(60));
            let mut v = 0;
            while Instant::now() < end {
                match core.clone().jam_watch(v).await {
                    Ok(e) if e.version != v => { v = e.version; println!("update {v} {}: {:#?}", e.reason, core.clone().jam_get().await) }
                    Ok(_) => {}
                    Err(e) => { println!("ERR {e}"); break }
                }
            }
        }
        "status" => println!("{:#?}", core.clone().jam_status(a(1)).await),
        "resolve" => {
            let tokens = args.iter().skip(2)
                .map(|t| fastify_core::JamToken { discovery_method: a(1), token: t.clone() })
                .collect();
            println!("{:#?}", core.clone().jam_resolve(tokens).await);
        }
        "broadcast" if matches!(a(1).as_str(), "on" | "off") => println!("{:?}", core.clone().jam_set_broadcast(a(1) == "on", a(2), a(3)).await),
        "accept" => println!("{:?}", core.clone().jam_accept_join_request(a(1)).await),
        "reject" => println!("{:?}", core.clone().jam_reject_join_request(a(1)).await),
        "rejectall" => println!("{:?}", core.clone().jam_reject_all_join_requests().await),
        "socialwatch" => {
            let end = Instant::now() + std::time::Duration::from_secs(a(1).parse().unwrap_or(60));
            let mut v = 0;
            while Instant::now() < end {
                match core.clone().jam_social_watch(v).await {
                    Ok(e) if e.version != v => { v = e.version; println!("update {v}: {e:#?}") }
                    Ok(_) => {}
                    Err(e) => { println!("ERR {e}"); break }
                }
            }
        }
        _ => eprintln!("jam get|start|preview <invite>|join <invite> [control]|leave <id>|queueonly <id> <bool>|watch [secs]|status [device]|resolve <method> <token>...|broadcast on|off [device-id name]|accept|reject <user>|rejectall|socialwatch [secs]"),
    }
}
