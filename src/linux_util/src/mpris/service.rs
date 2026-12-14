use base64::prelude::{BASE64_STANDARD, Engine as _};
use parking_lot::Mutex;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use zbus::Connection;
use zbus::fdo;
use zbus::interface;
use zbus::object_server::{Interface, InterfaceRef, SignalEmitter};
use zbus::{ObjectPath, OwnedVariant, Variant};

use super::projection;
use jfn_playback::sink_core;
use jfn_playback::{MediaMetadata, PlaybackEvent, PlaybackEventKind, PlaybackSnapshot, ScreenMode};

const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
// MPRIS clients poll Position and every event moves it, so it is never
// part of a changed set
const POLLED_PROPERTY: &str = "Position";

// ============================================================================
// Content + projected view
// ============================================================================

#[derive(Clone, Debug, Default)]
struct Content {
    metadata: MediaMetadata,
    pending_rate: f64,
    volume: f64,
    can_go_next: bool,
    can_go_previous: bool,
}

impl Content {
    fn fresh() -> Self {
        Self {
            metadata: MediaMetadata::default(),
            pending_rate: 1.0,
            volume: 1.0,
            can_go_next: false,
            can_go_previous: false,
        }
    }
}

fn insert_value(m: &mut HashMap<String, OwnedVariant>, key: &str, v: Variant<'_>) {
    match OwnedVariant::try_from(v) {
        Ok(ov) => {
            m.insert(key.to_string(), ov);
        }
        Err(e) => eprintln!("mpris: encode {key}: {e}"),
    }
}

static LAST_ART_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);
static ART_SEQ: AtomicU64 = AtomicU64::new(0);

fn decode_data_uri(uri: &str) -> Option<(Vec<u8>, String)> {
    let (header, payload) = uri.split_once(',')?;
    let media_type = header.strip_prefix("data:")?.strip_suffix(";base64")?;
    let bytes = BASE64_STANDARD.decode(payload).ok()?;
    let subtype = media_type.rsplit('/').next().unwrap_or_default();
    let ext = if !subtype.is_empty() && subtype.chars().all(|c| c.is_ascii_alphanumeric()) {
        subtype.to_ascii_lowercase()
    } else {
        "img".to_string()
    };
    Some((bytes, ext))
}

fn file_url(path: &Path) -> String {
    let mut url = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                url.push(char::from(byte));
            }
            _ => {
                let _ = write!(url, "%{byte:02X}");
            }
        }
    }
    url
}

/// Most MPRIS clients hand `mpris:artUrl` straight to an image loader that
/// only understands `file:`/`http(s):`, so the artwork is published as a file,
/// never as the `data:` URI it arrives in. The name changes every time so
/// clients that cache by URL pick new art up; the file it replaces is removed.
fn art_file_uri(data_uri: &str) -> String {
    if data_uri.is_empty() {
        return String::new();
    }
    let Some((bytes, ext)) = decode_data_uri(data_uri) else {
        eprintln!("mpris: album art is not a base64 data URI");
        return String::new();
    };

    let dir = jfn_paths::cache_dir().join("art");
    if let Err(e) = fs::create_dir_all(&dir) {
        eprintln!("mpris: create {}: {e}", dir.display());
        return String::new();
    }
    let seq = ART_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("art-{}-{seq}.{ext}", std::process::id()));
    if let Err(e) = fs::write(&path, &bytes) {
        eprintln!("mpris: write {}: {e}", path.display());
        return String::new();
    }

    let url = file_url(&path);
    let stale = LAST_ART_FILE.lock().replace(path);
    if let Some(stale) = stale {
        let _ = fs::remove_file(stale);
    }
    url
}

fn metadata_to_dict(meta: &MediaMetadata) -> HashMap<String, OwnedVariant> {
    let mut m = HashMap::new();
    // mpris:trackid is required by spec.
    if let Ok(track_id) = ObjectPath::try_from("/net/nullsum/JelliumDesktop/track/1") {
        insert_value(&mut m, "mpris:trackid", Variant::from(track_id));
    }
    if meta.duration_us > 0 {
        insert_value(&mut m, "mpris:length", Variant::from(meta.duration_us));
    }
    if !meta.title.is_empty() {
        insert_value(&mut m, "xesam:title", Variant::from(meta.title.as_str()));
    }
    if !meta.artist.is_empty() {
        insert_value(
            &mut m,
            "xesam:artist",
            Variant::from(vec![meta.artist.as_str()]),
        );
    }
    if !meta.album.is_empty() {
        insert_value(&mut m, "xesam:album", Variant::from(meta.album.as_str()));
    }
    if meta.track_number > 0 {
        insert_value(
            &mut m,
            "xesam:trackNumber",
            Variant::from(meta.track_number),
        );
    }
    if !meta.art_data_uri.is_empty() {
        insert_value(
            &mut m,
            "mpris:artUrl",
            Variant::from(meta.art_data_uri.as_str()),
        );
    }
    m
}

struct State {
    content: Content,
    snapshot: PlaybackSnapshot,
}

impl State {
    fn fresh() -> Self {
        Self {
            content: Content::fresh(),
            snapshot: PlaybackSnapshot::default(),
        }
    }

    fn derived(&self) -> projection::MprisDerived {
        projection::project(&projection::ProjectInput {
            phase: self.snapshot.phase,
            seeking: self.snapshot.seeking,
            buffering: self.snapshot.buffering,
            metadata_duration_us: self.content.metadata.duration_us,
            pending_rate: self.content.pending_rate,
        })
    }

    /// `metadata_active=false` -> clean transport while nothing is loaded.
    fn visible_metadata(&self) -> HashMap<String, OwnedVariant> {
        if self.derived().loaded {
            metadata_to_dict(&self.content.metadata)
        } else {
            metadata_to_dict(&MediaMetadata::default())
        }
    }
}

// ============================================================================
// D-Bus interface impls
// ============================================================================

struct Root {
    /// The name MPRIS clients show for this player.
    identity: &'static str,
    /// What this player offers beyond playback control; it has no window
    /// raise, quit or fullscreen path and no track list.
    offers: Offers,
    state: Arc<Mutex<State>>,
}

struct Offers {
    window: WindowOffers,
    track_list: bool,
    uri_schemes: Vec<String>,
    mime_types: Vec<String>,
}

/// What MPRIS clients may do to the window.
struct WindowOffers {
    raise: bool,
    quit: bool,
    set_fullscreen: bool,
}

#[interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported(format!(
            "{} cannot raise its window",
            self.identity
        )))
    }
    fn quit(&self) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported(format!(
            "{} cannot be quit over MPRIS",
            self.identity
        )))
    }

    #[zbus(property)]
    const fn identity(&self) -> &'static str {
        self.identity
    }
    #[zbus(property)]
    const fn can_quit(&self) -> bool {
        self.offers.window.quit
    }
    #[zbus(property)]
    const fn can_raise(&self) -> bool {
        self.offers.window.raise
    }
    #[zbus(property)]
    const fn can_set_fullscreen(&self) -> bool {
        self.offers.window.set_fullscreen
    }
    #[zbus(property)]
    fn fullscreen(&self) -> bool {
        matches!(
            self.state.lock().snapshot.screen,
            ScreenMode::Fullscreen { .. }
        )
    }
    #[zbus(property)]
    const fn has_track_list(&self) -> bool {
        self.offers.track_list
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        self.offers.uri_schemes.clone()
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        self.offers.mime_types.clone()
    }
}

struct Player {
    state: Arc<Mutex<State>>,
    requests: UnboundedSender<Request>,
    rates: RateRange,
}

/// What an MPRIS client asks of playback; the service loop carries it out.
enum Request {
    Transport(sink_core::MediaCommand),
    SeekToMs(i64),
    SetRate(f64),
}

/// The playback rates MPRIS clients may set.
struct RateRange {
    min: f64,
    max: f64,
}

impl Player {
    fn request(&self, request: Request) -> fdo::Result<()> {
        self.requests
            .send(request)
            .map_err(|e| fdo::Error::Failed(format!("playback request: {e}")))
    }
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    fn play(&self) -> fdo::Result<()> {
        self.request(Request::Transport(sink_core::MediaCommand::Play))
    }
    fn pause(&self) -> fdo::Result<()> {
        self.request(Request::Transport(sink_core::MediaCommand::Pause))
    }
    fn play_pause(&self) -> fdo::Result<()> {
        self.request(Request::Transport(sink_core::MediaCommand::PlayPause))
    }
    fn stop(&self) -> fdo::Result<()> {
        self.request(Request::Transport(sink_core::MediaCommand::Stop))
    }
    fn next(&self) -> fdo::Result<()> {
        self.request(Request::Transport(sink_core::MediaCommand::Next))
    }
    fn previous(&self) -> fdo::Result<()> {
        self.request(Request::Transport(sink_core::MediaCommand::Previous))
    }
    fn seek(&self, offset: i64) -> fdo::Result<()> {
        let cur = self.state.lock().snapshot.position_us;
        let new_pos = (cur + offset).max(0);
        self.request(Request::SeekToMs(new_pos / 1000))
    }
    fn set_position(&self, track: ObjectPath<'_>, position_us: i64) -> fdo::Result<()> {
        // Seeking applies to the current track whatever path MPRIS names.
        drop(track);
        self.request(Request::SeekToMs(position_us / 1000))
    }

    #[zbus(signal)]
    async fn seeked(emitter: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;

    #[zbus(property)]
    fn playback_status(&self) -> String {
        let status = self.state.lock().derived().status;
        match status {
            projection::MprisStatus::Playing => "Playing".to_string(),
            projection::MprisStatus::Paused => "Paused".to_string(),
            projection::MprisStatus::Stopped => "Stopped".to_string(),
        }
    }
    #[zbus(property)]
    fn rate(&self) -> f64 {
        self.state.lock().derived().rate
    }
    #[zbus(property)]
    fn set_rate(&self, value: f64) -> fdo::Result<()> {
        self.request(Request::SetRate(
            value.clamp(self.rates.min, self.rates.max),
        ))
    }
    #[zbus(property)]
    const fn minimum_rate(&self) -> f64 {
        self.rates.min
    }
    #[zbus(property)]
    const fn maximum_rate(&self) -> f64 {
        self.rates.max
    }
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedVariant> {
        self.state.lock().visible_metadata()
    }
    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.state.lock().content.volume
    }
    #[zbus(property)]
    fn position(&self) -> i64 {
        self.state.lock().snapshot.position_us
    }
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.state.lock().content.can_go_next
    }
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.state.lock().content.can_go_previous
    }
    #[zbus(property)]
    fn can_play(&self) -> bool {
        self.state.lock().derived().loaded
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.state.lock().derived().can_pause
    }
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        self.state.lock().derived().can_seek
    }
    #[zbus(property)]
    fn can_control(&self) -> bool {
        self.state.lock().derived().loaded
    }
}

pub enum Work {
    Start {
        service_name: String,
    },
    /// The playback-event subscription; its events are handled from here on.
    Events(UnboundedReceiver<PlaybackEvent>),
    Stop,
}

/// A live session-bus registration.
struct Bus {
    conn: Connection,
    service_name: String,
    state: Arc<Mutex<State>>,
    iface: InterfaceRef<Player>,
    last_props: HashMap<String, OwnedVariant>,
}

impl Bus {
    async fn release(self) {
        if let Err(e) = self.conn.release_name(self.service_name.as_str()).await {
            eprintln!("mpris: release name {}: {e}", self.service_name);
        }
    }
}

/// The next playback event; never resolves while there is no subscription.
async fn next_event(
    events: &mut Option<UnboundedReceiver<PlaybackEvent>>,
) -> Option<PlaybackEvent> {
    match events {
        Some(events) => events.recv().await,
        None => std::future::pending().await,
    }
}

pub async fn run(mut rx: UnboundedReceiver<Work>) {
    let (requests_tx, mut requests) = unbounded_channel();
    let mut bus: Option<Bus> = None;
    let mut events: Option<UnboundedReceiver<PlaybackEvent>> = None;
    loop {
        tokio::select! {
            // Work first: an event published after a `Start` was queued is
            // then always handled by the bus that `Start` connects.
            biased;
            work = rx.recv() => match work {
                Some(Work::Start { service_name }) => {
                    if bus.is_none() {
                        bus = connect(service_name, requests_tx.clone()).await;
                    }
                }
                Some(Work::Events(subscription)) => events = Some(subscription),
                Some(Work::Stop) => {
                    if let Some(bus) = bus.take() {
                        bus.release().await;
                    }
                }
                None => break,
            },
            Some(request) = requests.recv() => match request {
                Request::Transport(command) => sink_core::execute(command),
                Request::SeekToMs(ms) => sink_core::seek_to_ms(ms),
                Request::SetRate(rate) => jfn_mpv::api::jfn_mpv_set_speed(rate),
            },
            ev = next_event(&mut events) => match ev {
                Some(ev) => {
                    if let Some(bus) = bus.as_mut() {
                        handle_event(&ev, bus).await;
                    }
                }
                // The publisher is gone: no further events can arrive.
                None => events = None,
            },
        }
    }
    if let Some(bus) = bus.take() {
        bus.release().await;
    }
}

async fn connect(service_name: String, requests: UnboundedSender<Request>) -> Option<Bus> {
    let conn = match Connection::session().await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mpris: session bus connect failed: {e}");
            return None;
        }
    };

    let state = Arc::new(Mutex::new(State::fresh()));
    let root = Root {
        identity: "Jellium Desktop",
        offers: Offers {
            window: WindowOffers {
                raise: false,
                quit: false,
                set_fullscreen: false,
            },
            track_list: false,
            uri_schemes: Vec::new(),
            mime_types: Vec::new(),
        },
        state: Arc::clone(&state),
    };
    if let Err(e) = conn.object_server().at(MPRIS_PATH, root).await {
        eprintln!("mpris: register root iface: {e}");
        return None;
    }

    let player = Player {
        state: Arc::clone(&state),
        requests,
        rates: RateRange {
            min: 0.25,
            max: 2.0,
        },
    };
    if let Err(e) = conn.object_server().at(MPRIS_PATH, player).await {
        eprintln!("mpris: register player iface: {e}");
        return None;
    }

    let iface = match conn
        .object_server()
        .interface::<_, Player>(MPRIS_PATH)
        .await
    {
        Ok(iface) => iface,
        Err(e) => {
            eprintln!("mpris: resolve player iface: {e}");
            return None;
        }
    };
    let last_props = match player_properties(&iface).await {
        Ok(props) => props,
        Err(e) => {
            eprintln!("mpris: initial property snapshot: {e}");
            return None;
        }
    };

    if let Err(e) = conn.request_name(service_name.as_str()).await {
        eprintln!("mpris: request name {service_name}: {e}");
        return None;
    }
    eprintln!("mpris: registered as {service_name}");

    Some(Bus {
        conn,
        service_name,
        state,
        iface,
        last_props,
    })
}

async fn handle_event(ev: &PlaybackEvent, bus: &mut Bus) {
    let snap = ev.snapshot.clone();

    // last_snap_ tracks every snapshot so getPosition() reads the latest.
    bus.state.lock().snapshot = snap.clone();

    let mut do_recompute = false;
    let mut emit_seeked = false;
    {
        let mut s = bus.state.lock();
        match ev.kind {
            PlaybackEventKind::MetadataChanged => {
                // Same-Id dedup: same-Id setMetadata is a semantic no-op
                // (identical item). Otherwise empty art fields in the
                // incoming meta would clobber cached art from notifyArtwork
                // on every variant switch.
                if ev.metadata.id.is_empty() || ev.metadata.id != s.content.metadata.id {
                    s.content.metadata = ev.metadata.clone();
                    do_recompute = true;
                }
            }
            PlaybackEventKind::ArtworkChanged => {
                s.content.metadata.art_data_uri = art_file_uri(&ev.artwork_uri);
                do_recompute = true;
            }
            PlaybackEventKind::QueueCapsChanged => {
                s.content.can_go_next = ev.can_go_next;
                s.content.can_go_previous = ev.can_go_prev;
                do_recompute = true;
            }
            PlaybackEventKind::Started => {
                do_recompute = true;
                emit_seeked = true;
            }
            PlaybackEventKind::Seeked => {
                emit_seeked = true;
            }
            PlaybackEventKind::Paused
            | PlaybackEventKind::Finished
            | PlaybackEventKind::Canceled
            | PlaybackEventKind::Error
            | PlaybackEventKind::SeekingChanged
            | PlaybackEventKind::BufferingChanged
            | PlaybackEventKind::TrackLoaded
            | PlaybackEventKind::RateChanged => {
                do_recompute = true;
            }
            // MPRIS Position is polled, not signaled. Snapshot already
            // refreshed above so the property getter returns latest value.
            // Duration ships inside metadata; bare DurationChanged from mpv
            // isn't surfaced to MPRIS.
            PlaybackEventKind::PositionChanged
            | PlaybackEventKind::DurationChanged
            | PlaybackEventKind::MediaTypeChanged
            | PlaybackEventKind::FullscreenChanged
            | PlaybackEventKind::BufferedRangesChanged
            | PlaybackEventKind::DisplayHzChanged => {}
        }
        drop(s);
    }

    if do_recompute && let Err(e) = emit_properties_changed(&bus.iface, &mut bus.last_props).await {
        eprintln!("mpris: emit PropertiesChanged: {e}");
    }

    if emit_seeked
        && let Err(e) = Player::seeked(bus.iface.signal_emitter(), snap.position_us).await
    {
        eprintln!("mpris: emit Seeked: {e}");
    }
}

/// Every readable Player property, valued by the same getters that answer
/// `org.freedesktop.DBus.Properties.Get`.
async fn player_properties(
    iface: &InterfaceRef<Player>,
) -> zbus::Result<HashMap<String, OwnedVariant>> {
    let emitter = iface.signal_emitter();
    let conn = emitter.connection();
    let props = iface
        .get()
        .await
        .get_all(conn.object_server(), conn, None, emitter)
        .await?;
    Ok(props)
}

/// Entries of `next` that are absent from `last` or hold a different value.
fn changed_properties<'a>(
    last: &HashMap<String, OwnedVariant>,
    next: &'a HashMap<String, OwnedVariant>,
) -> zbus::Result<HashMap<&'a str, Variant<'a>>> {
    let mut changed = HashMap::new();
    for (name, value) in next {
        if name == POLLED_PROPERTY || last.get(name) == Some(value) {
            continue;
        }
        changed.insert(name.as_str(), value.try_clone()?.into());
    }
    Ok(changed)
}

/// One `PropertiesChanged` carrying every property whose value moved, after
/// which `last` becomes the new baseline. Emits nothing when nothing moved.
async fn emit_properties_changed(
    iface: &InterfaceRef<Player>,
    last: &mut HashMap<String, OwnedVariant>,
) -> zbus::Result<()> {
    let next = player_properties(iface).await?;
    let changed = changed_properties(last, &next)?;
    if !changed.is_empty() {
        fdo::Properties::properties_changed(
            iface.signal_emitter(),
            Player::name(),
            changed,
            Cow::Borrowed(&[]),
        )
        .await?;
    }
    *last = next;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props<'a>(
        entries: impl IntoIterator<Item = (&'a str, Variant<'a>)>,
    ) -> zbus::Result<HashMap<String, OwnedVariant>> {
        let mut out = HashMap::new();
        for (name, value) in entries {
            out.insert(name.to_string(), OwnedVariant::try_from(value)?);
        }
        Ok(out)
    }

    fn dict<'a>(
        entries: impl IntoIterator<Item = (&'a str, Variant<'a>)>,
    ) -> zbus::Result<Variant<'static>> {
        Ok(Variant::from(props(entries)?))
    }

    #[test]
    fn data_uri_decodes_to_bytes_and_extension() {
        assert_eq!(
            decode_data_uri("data:image/png;base64,aGk="),
            Some((b"hi".to_vec(), "png".to_string()))
        );
    }

    #[test]
    fn unusable_art_sources_are_rejected() {
        assert_eq!(decode_data_uri("https://example.com/art.jpg"), None);
        assert_eq!(decode_data_uri("data:image/png,raw"), None);
        assert_eq!(decode_data_uri("data:image/png;base64,not base64"), None);
    }

    #[test]
    fn compound_subtype_falls_back_to_generic_extension() {
        assert_eq!(
            decode_data_uri("data:image/svg+xml;base64,aGk="),
            Some((b"hi".to_vec(), "img".to_string()))
        );
    }

    #[test]
    fn file_url_escapes_reserved_bytes() {
        assert_eq!(
            file_url(Path::new("/tmp/a b/art-1.jpg")),
            "file:///tmp/a%20b/art-1.jpg"
        );
    }

    #[test]
    fn art_url_published_to_clients_is_never_a_data_uri() {
        let dir = std::env::temp_dir().join(format!("jellium-art-test-{}", std::process::id()));
        jfn_paths::set_cache_dir_override(dir.clone());

        let art = art_file_uri("data:image/jpeg;base64,aGk=");
        assert!(art.starts_with("file:///"), "{art}");
        assert!(
            Path::new(&art)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jpeg")),
            "{art}"
        );

        let written = LAST_ART_FILE
            .lock()
            .as_deref()
            .and_then(|p| fs::read(p).ok());
        assert_eq!(written, Some(b"hi".to_vec()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn position_is_never_reported() -> zbus::Result<()> {
        let last = props([("Position", Variant::from(0i64))])?;
        let next = props([("Position", Variant::from(5i64))])?;
        assert!(changed_properties(&last, &next)?.is_empty());
        Ok(())
    }

    #[test]
    fn equal_values_are_dropped() -> zbus::Result<()> {
        let last = props([("Rate", Variant::from(1.0f64))])?;
        let next = props([("Rate", Variant::from(1.0f64))])?;
        assert!(changed_properties(&last, &next)?.is_empty());
        Ok(())
    }

    #[test]
    fn new_keys_are_reported() -> zbus::Result<()> {
        let last = HashMap::new();
        let next = props([("CanPlay", Variant::from(true))])?;
        let changed = changed_properties(&last, &next)?;
        assert_eq!(changed.len(), 1);
        assert_eq!(changed.get("CanPlay"), Some(&Variant::from(true)));
        Ok(())
    }

    #[test]
    fn dict_values_compare_by_content() -> zbus::Result<()> {
        let a = dict([
            ("xesam:title", Variant::from("t")),
            ("xesam:album", Variant::from("a")),
        ])?;
        let b = dict([
            ("xesam:album", Variant::from("a")),
            ("xesam:title", Variant::from("t")),
        ])?;
        let last = props([("Metadata", a)])?;
        let next = props([("Metadata", b)])?;
        assert!(changed_properties(&last, &next)?.is_empty());
        Ok(())
    }
}
