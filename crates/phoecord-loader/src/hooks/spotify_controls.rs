//! SpotifyControls' player on the account panel (task 2.3.17; Vencord: SpotifyControls): after
//! `PanelView`'s render, while you are listening to Spotify, a card pinned just above the panel
//! (and above the call timer's row, if that is on) with the track, the artists and three buttons
//! (previous, play or pause, next). The card is [`Builders::overlay`]ed over the render's root
//! like the quick toggles' card, which moves up by [`crate::hooks::account::PLAYER_ROOM`] so that they never overlap.
//!
//! The card is the kit's ([`crate::ui::kit`], drawn by [`KitDraw`] as the chat bar's button is,
//! which ran on 0.1.0.2208); the buttons' clicks are routed here ([`route`]) and handed to a
//! function the loader gives, which delivers the plugin's menu entry on another thread. The track
//! comes from the plugin's note ([`phoecord_plugins::spotify_controls`]).
//!
//! A text element's string is never freed, so the card shows the title and the artists as they
//! are, cut to [`LONGEST`] characters, through the bounded string store ([`intern`]); when the
//! store is full the card is left out. There is no progress bar: its text would change every
//! second. The card follows the track by asking for a frame every [`POLL`] while the plugin is
//! on ([`Frames::request_in`]; a request is made only when the last one has come due).
//! **Not run on Phoenix** (2.5.1): where the card lands, that the buttons click, and that it
//! follows the track.

use crate::hooks::abi::Memory;
use crate::hooks::account::{PANEL_WIDTH, player_at};
use crate::hooks::element::{Block, Builders, holds_element};
use crate::hooks::frames::{Frames, has_come, now_ms};
use crate::hooks::guard::LogFn;
use crate::hooks::kit_draw::KitDraw;
use crate::hooks::style::{Direction, Length, Style};
use crate::hooks::view_wrap::{RenderCall, ViewHook};
use crate::ui::kit::{Node, Press, Size, Surface, Tone};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

/// The click keys of the player: past the chat bar's and the toolbox's.
pub const SPOTIFY_KEYS: usize = crate::hooks::click::ROUTED_KEYS + (5 << 20);
const KEY_PREVIOUS: usize = 0;
const KEY_TOGGLE: usize = 1;
const KEY_NEXT: usize = 2;
/// The longest title or artist line, in characters.
pub const LONGEST: usize = 38;
/// How often the card looks for a new track.
pub const POLL: Duration = Duration::from_secs(2);

/// What the card shows: the title and the artists.
pub type Track = (String, String);

/// What the buttons say, in the user's language.
#[derive(Clone, Debug)]
pub struct Labels {
    pub previous: String,
    pub toggle: String,
    pub next: String,
}

/// What a click on a button does: the plugin's menu entry id (`previous`, `toggle`, `next`).
pub type Press3 = Arc<dyn Fn(&'static str) + Send + Sync>;

/// `text` cut to `max` characters, with an ellipsis when it was longer.
pub fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

/// The card for a track.
pub fn card(track: &Track, labels: &Labels) -> Node {
    let button = |label: &str, id: &str, key: usize| {
        Node::button(label, Tone::Muted, Press { id: id.into(), key })
    };
    let mut lines = vec![Node::text(
        shorten(&track.0, LONGEST),
        Tone::Text,
        Size::Body,
    )];
    if !track.1.is_empty() {
        lines.push(Node::text(
            shorten(&track.1, LONGEST),
            Tone::Muted,
            Size::Small,
        ));
    }
    lines.push(Node::row(
        6.0,
        vec![
            button(&labels.previous, "phoecord-spotify-previous", KEY_PREVIOUS),
            button(&labels.toggle, "phoecord-spotify-toggle", KEY_TOGGLE),
            button(&labels.next, "phoecord-spotify-next", KEY_NEXT),
        ],
    ));
    Node::column(4.0, lines).surface(Surface::Card(Tone::Muted))
}

/// Routes the buttons' clicks to `press`. `false` when the route could not be made.
pub fn route(press: Press3) -> bool {
    crate::hooks::click::route(SPOTIFY_KEYS, move |key, _app| match key {
        KEY_PREVIOUS => press("previous"),
        KEY_TOGGLE => press("toggle"),
        KEY_NEXT => press("next"),
        _ => {}
    })
}

/// The surface.
pub struct SpotifyHook<M, T> {
    memory: M,
    builders: Builders,
    frames: Option<Frames>,
    track: T,
    labels: Labels,
    log: LogFn,
    off: AtomicBool,
    unasked: AtomicBool,
    /// When the next frame is due ([`now_ms`]); 0 when none is pending.
    due: AtomicU32,
}

impl<M: Memory + Send + Sync + 'static, T: Fn() -> Option<Track> + Send + Sync + 'static>
    SpotifyHook<M, T>
{
    /// # Safety
    /// `builders` (with text, styling, layout and clicks) and `frames` must be the client's own
    /// functions, and the hook registered only on `PanelView`'s render in that client.
    pub unsafe fn new(
        memory: M,
        builders: Builders,
        frames: Option<Frames>,
        track: T,
        labels: Labels,
        log: LogFn,
    ) -> SpotifyHook<M, T> {
        SpotifyHook {
            memory,
            builders,
            frames,
            track,
            labels,
            log,
            off: AtomicBool::new(false),
            unasked: AtomicBool::new(false),
            due: AtomicU32::new(0),
        }
    }

    fn turn_off(&self, why: &str) {
        if !self.off.swap(true, Ordering::AcqRel) {
            (self.log)(&format!("spotify controls: off ({why})"));
        }
    }

    /// Asks for this view to be rendered again in [`POLL`], unless an earlier request has not
    /// come due yet.
    fn poll(&self, call: &RenderCall) {
        let Some(frames) = &self.frames else {
            return;
        };
        let now = now_ms();
        let due = self.due.load(Ordering::Acquire);
        if due != 0 && !has_come(now, due) {
            return;
        }
        let deadline = now.wrapping_add(POLL.as_millis() as u32).max(1);
        // SAFETY: the window and context of the render that is running now.
        match unsafe { frames.request_in(&self.memory, call.window, call.cx, POLL) } {
            Ok(()) => self.due.store(deadline, Ordering::Release),
            Err(e) => {
                if !self.unasked.swap(true, Ordering::AcqRel) {
                    (self.log)(&format!("spotify controls: no next frame ({e:?})"));
                }
            }
        }
    }
}

impl<M: Memory + Send + Sync + 'static, T: Fn() -> Option<Track> + Send + Sync + 'static> ViewHook
    for SpotifyHook<M, T>
{
    fn after(&self, call: &RenderCall) {
        if self.off.load(Ordering::Acquire) {
            return;
        }
        // The plugin is on: look again soon, whether there is a track now or not.
        self.poll(call);
        let Some(track) = (self.track)() else {
            return;
        };
        // Checked before anything is built: an element made for nothing would never be dropped.
        if !holds_element(&self.memory, call.out) {
            self.turn_off("the render's output is not an element");
            return;
        }
        let kit = KitDraw {
            builders: &self.builders,
            key_base: SPOTIFY_KEYS,
        };
        // SAFETY: `new`'s contract: the functions are the client's own, and this runs from the
        // wrap of `PanelView`'s render, right after it, on the UI thread; each element built is
        // used once, right here.
        let drawn = unsafe {
            let Some(card) = kit.draw(&card(&track, &self.labels)) else {
                return;
            };
            let children = [card];
            let column = Block {
                style: Style {
                    flex: Some(Direction::Column),
                    width: Some(Length::Px(PANEL_WIDTH)),
                    blocks_hits: true,
                    ..Style::default()
                },
                children: &children,
                ..Block::default()
            };
            match self.builders.block(&column) {
                Ok(built) if built.styled => {
                    self.builders
                        .overlay(&self.memory, call.out, &[built.element], player_at())
                }
                Ok(_) => {
                    self.turn_off("the style layout is not in this client");
                    return;
                }
                Err(e) => Err(e),
            }
        };
        match drawn {
            Ok(true) => {}
            Ok(false) => self.turn_off("the card cannot be pinned in this client"),
            Err(e) => self.turn_off(&format!("nothing added: {e:?}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::found::View;
    use crate::hooks::element::stand_in;
    use std::sync::Mutex;

    struct Out(usize);

    impl Memory for Out {
        fn read(&self, addr: usize, buf: &mut [u8]) -> bool {
            let word = addr
                .checked_sub(self.0)
                .filter(|off| *off < 32 && off % 8 == 0)
                .map(|off| [0x11u64, 0x22, 0x33, 0][off / 8]);
            match word {
                Some(w) if buf.len() == 8 => {
                    buf.copy_from_slice(&w.to_le_bytes());
                    true
                }
                _ => false,
            }
        }
    }

    fn labels() -> Labels {
        Labels {
            previous: "Previous".into(),
            toggle: "Play/Pause".into(),
            next: "Next".into(),
        }
    }

    type TestHook = SpotifyHook<Out, Box<dyn Fn() -> Option<Track> + Send + Sync>>;

    fn hook(
        out: usize,
        builders: Builders,
        track: Option<Track>,
    ) -> (TestHook, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        let log: LogFn = Arc::new(move |line: &str| sink.lock().unwrap().push(line.into()));
        // SAFETY: the builders are the stand-ins; nothing is registered in a client.
        let hook = unsafe {
            SpotifyHook::new(
                Out(out),
                builders,
                None,
                Box::new(move || track.clone()) as Box<dyn Fn() -> Option<Track> + Send + Sync>,
                labels(),
                log,
            )
        };
        (hook, lines)
    }

    fn call(out: usize) -> RenderCall {
        RenderCall {
            view: View::AccountPanel,
            out,
            state: 0x10,
            window: 0x20,
            cx: 0x40,
        }
    }

    fn texts() -> Vec<String> {
        stand_in::take()
            .into_iter()
            .filter_map(|c| match c {
                stand_in::Call::Text { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn long_lines_are_cut_with_an_ellipsis() {
        assert_eq!(shorten("short", 10), "short");
        assert_eq!(shorten("abcdefghij", 5), "abcd\u{2026}");
        assert_eq!(
            shorten("\u{43f}\u{440}\u{438}\u{432}\u{435}\u{442}!", 4),
            "\u{43f}\u{440}\u{438}\u{2026}"
        );
    }

    #[test]
    fn a_track_is_a_card_with_its_lines_and_three_buttons() {
        let mut out = [0x11u64, 0x22, 0x33, 0];
        let at = (&raw mut out) as usize;
        let (hook, lines) = hook(at, stand_in::BUILDERS, Some(("Song".into(), "A; B".into())));
        stand_in::take();
        hook.after(&call(at));
        assert_eq!(texts(), ["Song", "A; B", "Previous", "Play/Pause", "Next"]);
        assert_ne!(out, [0x11, 0x22, 0x33, 0]);
        assert!(lines.lock().unwrap().is_empty());
    }

    #[test]
    fn without_a_track_nothing_is_built() {
        let mut out = [0x11u64, 0x22, 0x33, 0];
        let at = (&raw mut out) as usize;
        let (hook, lines) = hook(at, stand_in::BUILDERS, None);
        stand_in::take();
        hook.after(&call(at));
        assert!(stand_in::take().is_empty());
        assert_eq!(out, [0x11, 0x22, 0x33, 0]);
        assert!(lines.lock().unwrap().is_empty());
    }

    #[test]
    fn without_the_style_layout_nothing_is_drawn() {
        let mut out = [0x11u64, 0x22, 0x33, 0];
        let at = (&raw mut out) as usize;
        let plain = Builders {
            layout: false,
            ..stand_in::BUILDERS
        };
        let (hook, lines) = hook(at, plain, Some(("Song".into(), String::new())));
        hook.after(&call(at));
        hook.after(&call(at));
        assert_eq!(out, [0x11, 0x22, 0x33, 0]);
        assert_eq!(lines.lock().unwrap().len(), 1);
    }

    #[test]
    fn an_output_that_is_no_element_turns_the_surface_off_before_building() {
        let mut out = [0x11u64, 0x22, 0x33, 0];
        let at = (&raw mut out) as usize;
        let (hook, lines) = hook(at, stand_in::BUILDERS, Some(("Song".into(), String::new())));
        stand_in::take();
        hook.after(&call(0xdead_0000));
        hook.after(&call(at));
        assert!(stand_in::take().is_empty());
        assert_eq!(lines.lock().unwrap().len(), 1);
    }

    #[test]
    fn the_buttons_clicks_are_routed_to_the_plugins_entries() {
        let said = Arc::new(Mutex::new(Vec::new()));
        let sink = said.clone();
        assert!(route(Arc::new(move |entry| sink
            .lock()
            .unwrap()
            .push(entry))));
        // The route is the click module's own; here only that it can be made.
        assert!(said.lock().unwrap().is_empty());
        assert_eq!(KEY_NEXT, 2);
    }
}
