//! Window visibility state. Decisions come from `jfn_tray::policy`; this module
//! owns the state and performs the window operation.

use std::convert::Infallible;
use std::time::Duration;

use jfn_config::{CurrentSettings, Settings};
use jfn_platform_abi::{LivePlatform, WindowVisibility};
use jfn_playback::sink_core::{MediaCommand, execute};
use jfn_playback::{CoordinatorHandle, MediaType, PlaybackEvent, PlaybackEventKind, PlaybackPhase};
use jfn_tray::policy::{
    CloseAction, PlaybackAction, VisibilityAction, on_activate, on_close, on_hide, on_video_mode,
    on_video_resumed,
};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{oneshot, watch};
use tokio::task::{JoinError, JoinHandle};
use tokio::time::Instant;

/// Playback reports its end per file, so a queue advancing to the next episode
/// arrives here identically to a queue running out: a video-mode false edge,
/// with the next file's true edge following a moment later. Hiding on the spot
/// makes the window flap at every episode boundary. Waiting costs a few
/// seconds of empty window at a real end and nothing the rest of the time.
///
/// `can_go_next` would answer this precisely, but it rides only on
/// `QueueCapsChanged` and reads false on every `Finished` event, so it would
/// have to be cached and trusted; a delay has the better failure mode.
const HIDE_GRACE: Duration = Duration::from_secs(5);

enum Command {
    Show(Option<String>),
    Activate(Option<String>),
    TrayRegistered(CurrentSettings),
}

#[derive(Clone)]
pub struct VisibilityHandle {
    commands: UnboundedSender<Command>,
    tray: watch::Receiver<bool>,
}

impl VisibilityHandle {
    pub fn show(&self, token: Option<String>) {
        self.send(Command::Show(token));
    }

    pub fn activate(&self, token: Option<String>) {
        self.send(Command::Activate(token));
    }

    pub fn tray_registered(&self, settings: CurrentSettings) {
        self.send(Command::TrayRegistered(settings));
    }

    #[must_use]
    pub fn tray(&self) -> watch::Receiver<bool> {
        self.tray.clone()
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_err() {
            tracing::debug!(target: "Main", "window visibility has ended; request dropped");
        }
    }
}

pub struct Visibility {
    stop: oneshot::Sender<Infallible>,
    task: JoinHandle<()>,
}

impl Visibility {
    #[must_use]
    pub fn start(
        rt: &tokio::runtime::Handle,
        live: LivePlatform,
        playback: CoordinatorHandle,
        close_requests: UnboundedReceiver<()>,
    ) -> (Self, VisibilityHandle) {
        let (stop, stopped) = oneshot::channel();
        let (commands, commanded) = mpsc::unbounded_channel();
        let (tray_registered, tray) = watch::channel(false);
        let events = playback.subscribe_events();
        let window = Window {
            live,
            playback,
            tray_registered,
        };
        let task = rt.spawn(window.run(stopped, commanded, close_requests, events));
        (Self { stop, task }, VisibilityHandle { commands, tray })
    }

    /// # Errors
    /// Fails when the task panicked.
    pub async fn stop(self) -> Result<(), JoinError> {
        drop(self.stop);
        self.task.await
    }
}

struct Window {
    live: LivePlatform,
    playback: CoordinatorHandle,
    tray_registered: watch::Sender<bool>,
}

impl Window {
    async fn run(
        self,
        mut stopped: oneshot::Receiver<Infallible>,
        mut commands: UnboundedReceiver<Command>,
        mut close_requests: UnboundedReceiver<()>,
        mut events: UnboundedReceiver<PlaybackEvent>,
    ) {
        let mut state = State::default();
        let mut settings: Option<CurrentSettings> = None;
        loop {
            let hide_at = state.hide_at();
            let effects = tokio::select! {
                _ = &mut stopped => return,
                Some(command) = commands.recv() => match command {
                    Command::Show(token) => state.present(token),
                    Command::Activate(token) => state.activate(self.focused(), token),
                    Command::TrayRegistered(current) => {
                        settings = Some(current);
                        self.tray_registered.send_replace(true);
                        continue;
                    }
                },
                Some(()) = close_requests.recv() => {
                    let close_to_tray = settings
                        .as_ref()
                        .is_some_and(|settings| settings.read(Settings::close_to_tray));
                    state.close(settings.is_some(), close_to_tray)
                }
                Some(event) = events.recv() => state.playback(&event, Instant::now()),
                () = at(hide_at) => state.hide_due(),
            };
            for effect in effects {
                self.perform(effect);
            }
        }
    }

    fn focused(&self) -> bool {
        self.live.lease().is_some_and(|lease| {
            lease
                .platform()
                .window_visibility()
                .is_some_and(WindowVisibility::is_active)
        })
    }

    fn perform(&self, effect: Effect) {
        match effect {
            Effect::Map => self.with_window(|window| window.set_visible(true)),
            Effect::Unmap => self.with_window(|window| window.set_visible(false)),
            Effect::Raise(token) => self.with_window(|window| window.activate(&token)),
            Effect::Pause => {
                if let Err(error) = execute(MediaCommand::Pause, &self.playback) {
                    tracing::error!(target: "Main", "pausing for a hidden window: {error}");
                }
            }
            Effect::Quit => self.playback.shutdown().request(),
        }
    }

    fn with_window(&self, operation: impl FnOnce(&dyn WindowVisibility)) {
        if let Some(lease) = self.live.lease()
            && let Some(window) = lease.platform().window_visibility()
        {
            operation(window);
        }
    }
}

async fn at(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Effect {
    Map,
    Unmap,
    Raise(String),
    Pause,
    Quit,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Screen {
    #[default]
    Shown,
    Hiding(Instant),
    Hidden,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Raiser {
    #[default]
    User,
    Playback,
}

#[derive(Default)]
struct State {
    screen: Screen,
    raiser: Raiser,
    video_playing: bool,
}

impl State {
    const fn hide_at(&self) -> Option<Instant> {
        match self.screen {
            Screen::Hiding(deadline) => Some(deadline),
            Screen::Shown | Screen::Hidden => None,
        }
    }

    fn hidden(&self) -> bool {
        self.screen == Screen::Hidden
    }

    fn map(&mut self) -> Vec<Effect> {
        match std::mem::replace(&mut self.screen, Screen::Shown) {
            Screen::Hidden => vec![Effect::Map],
            Screen::Shown | Screen::Hiding(_) => Vec::new(),
        }
    }

    fn unmap(&mut self) -> Vec<Effect> {
        match std::mem::replace(&mut self.screen, Screen::Hidden) {
            Screen::Hidden => Vec::new(),
            Screen::Shown | Screen::Hiding(_) => vec![Effect::Unmap],
        }
    }

    /// Clears the raiser: a window the user asked for stays up when playback
    /// ends.
    fn present(&mut self, token: Option<String>) -> Vec<Effect> {
        self.raiser = Raiser::User;
        let mut effects = self.map();
        effects.extend(token.map(Effect::Raise));
        effects
    }

    /// Pauses first, so the last frame is not decoded into a surface that is
    /// about to be unmapped.
    fn hide(&mut self) -> Vec<Effect> {
        let mut effects = match on_hide(self.video_playing) {
            PlaybackAction::Pause => vec![Effect::Pause],
            PlaybackAction::Nothing => Vec::new(),
        };
        effects.extend(self.unmap());
        effects
    }

    fn activate(&mut self, focused: bool, token: Option<String>) -> Vec<Effect> {
        match on_activate(self.hidden(), focused) {
            VisibilityAction::Show => self.present(token),
            VisibilityAction::Hide => self.hide(),
            VisibilityAction::Nothing => Vec::new(),
        }
    }

    fn close(&mut self, tray_registered: bool, close_to_tray: bool) -> Vec<Effect> {
        match on_close(tray_registered, close_to_tray) {
            CloseAction::Hide => self.hide(),
            CloseAction::Quit => vec![Effect::Quit],
        }
    }

    fn hide_due(&mut self) -> Vec<Effect> {
        self.raiser = Raiser::User;
        self.unmap()
    }

    fn playback(&mut self, event: &PlaybackEvent, now: Instant) -> Vec<Effect> {
        let mut effects = match event.kind {
            PlaybackEventKind::MetadataChanged => {
                self.video_mode(event.metadata.media_type == MediaType::Video, now)
            }
            PlaybackEventKind::Finished
            | PlaybackEventKind::Canceled
            | PlaybackEventKind::Error => self.video_mode(false, now),
            _ => Vec::new(),
        };
        if matches!(
            event.kind,
            PlaybackEventKind::Started
                | PlaybackEventKind::Paused
                | PlaybackEventKind::Finished
                | PlaybackEventKind::Canceled
                | PlaybackEventKind::Error
                | PlaybackEventKind::MediaTypeChanged
        ) {
            let playing = event.snapshot.phase == PlaybackPhase::Playing
                && event.snapshot.media_type == MediaType::Video;
            let resumed = playing && !std::mem::replace(&mut self.video_playing, playing);
            self.video_playing = playing;
            if resumed {
                effects.extend(self.video_resumed());
            }
        }
        effects
    }

    /// Leaves the raiser alone rather than setting it: it already records
    /// whether the window was the user's or playback's, and resuming does not
    /// change whose it is. Setting it here would make a window the user had
    /// open before hiding vanish when playback ends.
    fn video_resumed(&mut self) -> Vec<Effect> {
        match on_video_resumed(self.hidden()) {
            VisibilityAction::Show => self.map(),
            VisibilityAction::Hide | VisibilityAction::Nothing => {
                self.keep_shown();
                Vec::new()
            }
        }
    }

    const fn keep_shown(&mut self) {
        if matches!(self.screen, Screen::Hiding(_)) {
            self.screen = Screen::Shown;
        }
    }

    fn video_mode(&mut self, active: bool, now: Instant) -> Vec<Effect> {
        let (action, by_playback) =
            on_video_mode(active, self.hidden(), self.raiser == Raiser::Playback);
        let raiser = if by_playback {
            Raiser::Playback
        } else {
            Raiser::User
        };
        match action {
            VisibilityAction::Show => {
                self.raiser = raiser;
                self.map()
            }
            // The raiser stays playback until the deferred hide actually fires:
            // if the next episode arrives first the window was never playback's
            // to give back, and the eventual real end still needs to find it.
            VisibilityAction::Hide => {
                if !self.hidden() {
                    self.screen = Screen::Hiding(now + HIDE_GRACE);
                }
                Vec::new()
            }
            VisibilityAction::Nothing => {
                self.raiser = raiser;
                if active {
                    self.keep_shown();
                }
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jfn_playback::{MediaMetadata, PlaybackSnapshot};

    fn event(kind: PlaybackEventKind, phase: PlaybackPhase, media: MediaType) -> PlaybackEvent {
        PlaybackEvent {
            kind,
            flag: false,
            error_message: String::new(),
            snapshot: PlaybackSnapshot {
                phase,
                media_type: media,
                ..PlaybackSnapshot::default()
            },
            metadata: MediaMetadata {
                media_type: media,
                ..MediaMetadata::default()
            },
            artwork_uri: String::new(),
            can_go_next: false,
            can_go_prev: false,
        }
    }

    fn metadata(media: MediaType) -> PlaybackEvent {
        event(
            PlaybackEventKind::MetadataChanged,
            PlaybackPhase::Starting,
            media,
        )
    }

    fn started(media: MediaType) -> PlaybackEvent {
        event(PlaybackEventKind::Started, PlaybackPhase::Playing, media)
    }

    fn finished() -> PlaybackEvent {
        event(
            PlaybackEventKind::Finished,
            PlaybackPhase::Stopped,
            MediaType::Video,
        )
    }

    fn raised_by_video(now: Instant) -> State {
        let mut state = State::default();
        assert_eq!(state.close(true, true), [Effect::Unmap]);
        assert_eq!(
            state.playback(&metadata(MediaType::Video), now),
            [Effect::Map]
        );
        assert_eq!(state.playback(&started(MediaType::Video), now), []);
        state
    }

    #[test]
    fn a_close_quits_without_a_tray() {
        let mut state = State::default();
        assert_eq!(state.close(false, true), [Effect::Quit]);
        assert!(!state.hidden());
    }

    #[test]
    fn hiding_pauses_video_and_leaves_audio_alone() {
        let now = Instant::now();
        let mut state = State::default();
        state.playback(&started(MediaType::Audio), now);
        assert_eq!(state.close(true, true), [Effect::Unmap]);
        assert_eq!(state.present(None), [Effect::Map]);
        state.playback(&started(MediaType::Video), now);
        assert_eq!(state.close(true, true), [Effect::Pause, Effect::Unmap]);
    }

    #[test]
    fn a_window_playback_raised_hides_again_after_the_grace() {
        let now = Instant::now();
        let mut state = raised_by_video(now);
        assert_eq!(state.playback(&finished(), now), []);
        assert_eq!(state.hide_at(), Some(now + HIDE_GRACE));
        assert_eq!(state.hide_due(), [Effect::Unmap]);
        assert!(state.hidden());
    }

    #[test]
    fn the_next_episode_cancels_the_hide_and_the_last_one_still_hides() {
        let now = Instant::now();
        let mut state = raised_by_video(now);
        state.playback(&finished(), now);
        assert_eq!(state.playback(&metadata(MediaType::Video), now), []);
        assert_eq!(state.hide_at(), None);
        state.playback(&started(MediaType::Video), now);
        state.playback(&finished(), now);
        assert_eq!(state.hide_at(), Some(now + HIDE_GRACE));
    }

    #[test]
    fn a_window_the_user_asked_for_stays_up_when_playback_ends() {
        let now = Instant::now();
        let mut state = raised_by_video(now);
        state.playback(&finished(), now);
        assert_eq!(
            state.present(Some("token".to_owned())),
            [Effect::Raise("token".to_owned())]
        );
        assert_eq!(state.hide_at(), None);
        state.playback(&finished(), now);
        assert_eq!(state.hide_at(), None);
    }

    #[test]
    fn resuming_video_shows_the_users_window_and_keeps_it_theirs() {
        let now = Instant::now();
        let mut state = State::default();
        state.playback(&metadata(MediaType::Video), now);
        state.playback(&started(MediaType::Video), now);
        assert_eq!(state.close(true, true), [Effect::Pause, Effect::Unmap]);
        state.playback(
            &event(
                PlaybackEventKind::Paused,
                PlaybackPhase::Paused,
                MediaType::Video,
            ),
            now,
        );
        assert_eq!(
            state.playback(&started(MediaType::Video), now),
            [Effect::Map]
        );
        state.playback(&finished(), now);
        assert_eq!(state.hide_at(), None);
    }

    #[test]
    fn a_click_hides_only_the_focused_window() {
        let mut state = State::default();
        assert_eq!(state.activate(false, None), []);
        assert_eq!(state.activate(true, None), [Effect::Unmap]);
        assert_eq!(state.activate(false, None), [Effect::Map]);
    }
}
