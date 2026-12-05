//! SpotifyControls: what you are listening to on Spotify, and buttons to skip and pause it
//! (Vencord: SpotifyControls).
//!
//! Ported from Vencord `src/plugins/spotifyControls` (GPL-3.0-or-later, Copyright (c) 2022
//! Vendicated and contributors; authors Ven, afn, Samwich). Vencord draws a player above the
//! account panel with the track, a progress bar and previous / play-pause / next buttons, and
//! calls Spotify's Web API with the token of the Spotify account linked to Discord.
//!
//! The plugin keeps what the UI hook of the same process (Phoenix, task 2.3.17) draws
//! ([`shared_player`]): the track you are listening to, taken from your Spotify "Listening to"
//! activity as it passes through (the presence the client sends, and your sessions in
//! `SESSIONS_REPLACE`: `details` is the title, `state` the artists, `timestamps` the span). The
//! buttons are three entries of the channel menu ([`MENU_PREVIOUS`], [`MENU_TOGGLE`],
//! [`MENU_NEXT`]), which the hook delivers on a click and which work from the menu too.
//!
//! A button gets the access token of your linked Spotify account from Discord (`GET
//! /users/@me/connections`, then `.../connections/spotify/{id}/access-token`, through
//! [`Host::rest`]) and calls `api.spotify.com` with it as a bearer token. That is the one place a
//! plugin may send an `Authorization` header ([`phoecord_core::plugin::AUTHORIZED_HOSTS`], owner's
//! decision of 2026-12-05); the token is kept in memory for 50 minutes and never logged or
//! stored. Spotify answers `403` without Premium and `404` with no active device; both are told
//! to the user. Not ported: the progress bar's seeking, volume, shuffle and repeat, the cover as
//! the panel's background.
//!
//! Unverified against a live client: the field names of the Spotify activity (as in
//! SpotifyShareCommands) and the connection routes.

use phoecord_core::plugin::HostResponse;
use phoecord_core::{
    Event, EventKind, Host, Manifest, MenuEntry, MenuKind, Plugin, UiEvent, Val, Verdict,
};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

const PLUGIN_ID: &str = "spotify_controls";
/// The channel menu entries, which the buttons of the player deliver.
pub const MENU_PREVIOUS: &str = "previous";
pub const MENU_TOGGLE: &str = "toggle";
pub const MENU_NEXT: &str = "next";
const API: &str = "https://api.spotify.com/v1/me/player";
/// Gateway opcode of a presence update.
const PRESENCE: i64 = 3;
/// Activity type "Listening to".
const LISTENING: i64 = 2;
/// Spotify's tokens last an hour; one is renewed well before.
const TOKEN_LIFE: Duration = Duration::from_secs(50 * 60);

/// What the player shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Now {
    pub title: String,
    /// The artists as Spotify's activity gives them: `A; B`.
    pub artists: String,
    /// When the track began and ends, in Unix milliseconds, if the activity says.
    pub start: Option<i64>,
    pub end: Option<i64>,
}

impl Now {
    /// `(seconds played, seconds in all)` at `now_ms` (Unix milliseconds), if the span is known
    /// and sensible.
    pub fn progress(&self, now_ms: i64) -> Option<(u64, u64)> {
        let (start, end) = (self.start?, self.end?);
        let total = end.checked_sub(start).filter(|t| *t > 0)?;
        let played = now_ms.saturating_sub(start).clamp(0, total);
        Some(((played / 1000) as u64, (total / 1000) as u64))
    }
}

/// The note of the built-in plugin, which a UI hook in the same process reads.
#[derive(Default)]
pub struct Player {
    now: Mutex<Option<Now>>,
}

impl Player {
    fn lock(&self) -> MutexGuard<'_, Option<Now>> {
        self.now.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The track you are listening to; `None` when you are not.
    pub fn now(&self) -> Option<Now> {
        self.lock().clone()
    }

    fn set(&self, now: Option<Now>) {
        *self.lock() = now;
    }

    /// Forgets the track (the plugin was switched off, or a new gateway session began).
    pub fn clear(&self) {
        self.set(None);
    }
}

pub fn shared_player() -> Arc<Player> {
    static SHARED: OnceLock<Arc<Player>> = OnceLock::new();
    SHARED.get_or_init(Arc::default).clone()
}

pub struct SpotifyControls {
    manifest: Manifest,
    player: Arc<Player>,
    /// The access token and when it was got.
    token: Mutex<Option<(String, Instant)>>,
}

impl SpotifyControls {
    pub fn new() -> SpotifyControls {
        SpotifyControls::with_player(Arc::default())
    }

    /// A plugin that writes its note to `player`.
    pub fn with_player(player: Arc<Player>) -> SpotifyControls {
        let mut manifest = Manifest::new(
            PLUGIN_ID,
            "SpotifyControls",
            env!("CARGO_PKG_VERSION"),
            "Show what you are listening to on Spotify and skip or pause it",
        );
        manifest.authors = vec!["Ven".into(), "afn".into(), "Samwich".into()];
        manifest.vencord = Some("SpotifyControls".into());
        manifest.fetch = vec!["api.spotify.com".into()];
        manifest.menu = vec![
            MenuEntry::new(MENU_PREVIOUS, "menu-spotify-previous").in_menu(MenuKind::Channel),
            MenuEntry::new(MENU_TOGGLE, "menu-spotify-toggle").in_menu(MenuKind::Channel),
            MenuEntry::new(MENU_NEXT, "menu-spotify-next").in_menu(MenuKind::Channel),
        ];
        SpotifyControls {
            manifest,
            player,
            token: Mutex::new(None),
        }
    }

    fn token_lock(&self) -> MutexGuard<'_, Option<(String, Instant)>> {
        self.token.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The access token of the Spotify account linked to Discord: the one kept, unless it is
    /// `fresh` that is wanted or the kept one is old.
    fn token(&self, host: &mut dyn Host, fresh: bool) -> Result<String, String> {
        if !fresh
            && let Some((token, at)) = &*self.token_lock()
            && at.elapsed() < TOKEN_LIFE
        {
            return Ok(token.clone());
        }
        let connections = ok_body(host.rest("GET", "/users/@me/connections", None)?)?;
        let account = connections
            .as_list()
            .iter()
            .find(|c| c.str_at(&["type"]) == Some("spotify"))
            .and_then(|c| c.str_at(&["id"]))
            .ok_or("no Spotify account is linked")?
            .to_string();
        // The id comes from Discord, but goes into a route: only what an id is made of.
        if account.is_empty()
            || !account
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err("odd Spotify account id".into());
        }
        let route = format!("/users/@me/connections/spotify/{account}/access-token");
        let body = ok_body(host.rest("GET", &route, None)?)?;
        let token = body
            .str_at(&["access_token"])
            .filter(|t| !t.is_empty())
            .ok_or("Discord gave no Spotify token")?
            .to_string();
        *self.token_lock() = Some((token.clone(), Instant::now()));
        Ok(token)
    }

    /// One call to Spotify's player; a `401` renews the token once.
    fn call(&self, host: &mut dyn Host, method: &str, path: &str) -> Result<HostResponse, String> {
        let url = format!("{API}{path}");
        for fresh in [false, true] {
            let token = self.token(host, fresh)?;
            let bearer = format!("Bearer {token}");
            let answer = host.fetch_with(method, &url, &[("Authorization", &bearer)], None)?;
            if answer.status != 401 {
                return Ok(answer);
            }
        }
        Err("Spotify refused the token".into())
    }

    fn run(&self, host: &mut dyn Host, entry: &str) -> Result<(), String> {
        let answer = match entry {
            MENU_PREVIOUS => self.call(host, "POST", "/previous")?,
            MENU_NEXT => self.call(host, "POST", "/next")?,
            MENU_TOGGLE => {
                let state = self.call(host, "GET", "")?;
                let playing = state.body.as_ref().and_then(|b| b.at(&["is_playing"]));
                // `204`: no active device. Playing is then what the user most likely wants.
                let path = if matches!(playing, Some(Val::Bool(true))) {
                    "/pause"
                } else {
                    "/play"
                };
                self.call(host, "PUT", path)?
            }
            _ => return Ok(()),
        };
        match answer.status {
            200..=299 => Ok(()),
            403 => Err(host.t("spotify_controls-premium", &[])),
            404 => Err(host.t("spotify_controls-no-device", &[])),
            status => Err(format!("HTTP {status}")),
        }
    }
}

/// The JSON of a successful answer.
fn ok_body(answer: HostResponse) -> Result<Val, String> {
    match answer {
        HostResponse {
            status: 200..=299,
            body: Some(body),
            ..
        } => Ok(body),
        HostResponse { status, .. } => Err(format!("HTTP {status}")),
    }
}

impl Default for SpotifyControls {
    fn default() -> Self {
        Self::new()
    }
}

/// A Spotify "Listening to" activity in a list of activities, as [`Now`].
fn spotify(activities: &Val) -> Option<Now> {
    let a = activities.as_list().iter().find(|a| {
        a.get("type").and_then(Val::as_i64) == Some(LISTENING)
            && a.str_at(&["name"]) == Some("Spotify")
    })?;
    let title = a
        .str_at(&["details"])
        .filter(|s| !s.is_empty())?
        .to_string();
    Some(Now {
        title,
        artists: a.str_at(&["state"]).unwrap_or_default().to_string(),
        start: a.at(&["timestamps", "start"]).and_then(Val::as_i64),
        end: a.at(&["timestamps", "end"]).and_then(Val::as_i64),
    })
}

impl Plugin for SpotifyControls {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn wants(&self, event: &EventKind) -> bool {
        match event {
            EventKind::Send { op } => *op == PRESENCE,
            EventKind::Dispatch { name } => matches!(*name, "SESSIONS_REPLACE" | "READY"),
            EventKind::Ui { name } => *name == "channel_menu_action",
            _ => false,
        }
    }

    fn wants_gateway(&self) -> bool {
        true
    }

    fn on_event(&self, host: &mut dyn Host, event: Event<'_>) -> Verdict {
        match event {
            Event::Send { op, payload } if op == PRESENCE => {
                if let Some(activities) = payload.at(&["d", "activities"]) {
                    self.player.set(spotify(activities));
                }
            }
            Event::Dispatch {
                name: "SESSIONS_REPLACE",
                payload,
                ..
            } => {
                let found = crate::state::dispatch_data(payload)
                    .as_list()
                    .iter()
                    .find_map(|s| s.get("activities").and_then(spotify));
                self.player.set(found);
            }
            // A new gateway session: what the old one said about the track is no longer known.
            Event::Dispatch { name: "READY", .. } => self.player.clear(),
            Event::Ui(UiEvent::ChannelMenuAction { entry, .. }) => {
                if let Err(why) = self.run(host, entry) {
                    let title = host.t("spotify_controls-title", &[]);
                    host.notify(&title, &why);
                }
            }
            _ => {}
        }
        Verdict::Pass
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{Rec, j};

    const LISTENING_TO: &str = r#"{"op":3,"d":{"activities":[
        {"type":0,"name":"Game"},
        {"type":2,"name":"Spotify","sync_id":"T1","details":"Song","state":"A; B",
         "timestamps":{"start":1000000,"end":1200000}}]}}"#;

    fn plugin() -> (SpotifyControls, Arc<Player>) {
        let player = Arc::new(Player::default());
        (SpotifyControls::with_player(player.clone()), player)
    }

    fn presence(p: &SpotifyControls, h: &mut Rec, frame: &str) {
        let mut payload = j(frame);
        assert_eq!(
            p.on_event(
                h,
                Event::Send {
                    op: 3,
                    payload: &mut payload
                }
            ),
            Verdict::Pass
        );
        assert_eq!(payload, j(frame), "the presence is never changed");
    }

    fn press(p: &SpotifyControls, h: &mut Rec, entry: &str) {
        p.on_event(
            h,
            Event::Ui(UiEvent::ChannelMenuAction {
                entry,
                channel_id: 0,
                guild_id: None,
            }),
        );
    }

    /// A host that answers the two token routes.
    fn linked() -> Rec {
        Rec::default()
            .answer(
                "GET",
                "/users/@me/connections",
                200,
                r#"[{"type":"github","id":"1"},{"type":"spotify","id":"sp9"}]"#,
            )
            .answer(
                "GET",
                "/users/@me/connections/spotify/sp9/access-token",
                200,
                r#"{"access_token":"TOK"}"#,
            )
    }

    #[test]
    fn the_track_is_learned_from_the_presence_and_forgotten_when_it_stops() {
        let (p, player) = plugin();
        let mut h = Rec::default();
        presence(&p, &mut h, LISTENING_TO);
        let now = player.now().unwrap();
        assert_eq!((now.title.as_str(), now.artists.as_str()), ("Song", "A; B"));
        assert_eq!(now.progress(1_060_000), Some((60, 200)));
        assert_eq!(now.progress(5_000_000), Some((200, 200)));
        presence(&p, &mut h, r#"{"op":3,"d":{"activities":[]}}"#);
        assert!(player.now().is_none());
    }

    #[test]
    fn a_track_is_learned_from_sessions_replace_and_a_new_ready_clears_it() {
        let (p, player) = plugin();
        let mut h = Rec::default();
        let mut frame = j(r#"{"op":0,"t":"SESSIONS_REPLACE","d":[
            {"session_id":"a","activities":[]},
            {"session_id":"b","activities":[{"type":2,"name":"Spotify","details":"T2"}]}]}"#);
        p.on_event(
            &mut h,
            Event::Dispatch {
                name: "SESSIONS_REPLACE",
                payload: &mut frame,
                extra: &mut Vec::new(),
            },
        );
        assert_eq!(player.now().unwrap().title, "T2");
        let mut ready = j(r#"{"op":0,"t":"READY","d":{}}"#);
        p.on_event(
            &mut h,
            Event::Dispatch {
                name: "READY",
                payload: &mut ready,
                extra: &mut Vec::new(),
            },
        );
        assert!(player.now().is_none());
    }

    #[test]
    fn next_calls_spotify_with_the_linked_accounts_token() {
        let (p, _) = plugin();
        let mut h = linked().answer_fetch(
            "POST",
            "https://api.spotify.com/v1/me/player/next",
            204,
            "null",
        );
        press(&p, &mut h, MENU_NEXT);
        assert_eq!(h.fetch_calls.len(), 1);
        let (call, headers, _) = &h.fetch_calls[0];
        assert_eq!(call, "POST https://api.spotify.com/v1/me/player/next");
        assert_eq!(
            headers,
            &[("Authorization".to_string(), "Bearer TOK".to_string())]
        );
        // No complaint; the token is kept for the next press.
        assert!(h.notes.is_empty());
        press(&p, &mut h, MENU_NEXT);
        let tokens = h
            .rest_calls
            .iter()
            .filter(|(c, _)| c.contains("access-token"))
            .count();
        assert_eq!(tokens, 1);
    }

    #[test]
    fn the_toggle_pauses_what_plays_and_plays_what_does_not() {
        let (p, _) = plugin();
        let state = "https://api.spotify.com/v1/me/player";
        let mut h = linked()
            .answer_fetch("GET", state, 200, r#"{"is_playing":true}"#)
            .answer_fetch("PUT", &format!("{state}/pause"), 204, "null");
        press(&p, &mut h, MENU_TOGGLE);
        assert_eq!(h.fetch_calls[1].0, format!("PUT {state}/pause"));
        let (p, _) = plugin();
        let mut h = linked()
            .answer_fetch("GET", state, 204, "null")
            .answer_fetch("PUT", &format!("{state}/play"), 204, "null");
        press(&p, &mut h, MENU_TOGGLE);
        assert_eq!(h.fetch_calls[1].0, format!("PUT {state}/play"));
    }

    #[test]
    fn failures_are_told_and_a_rejected_token_is_renewed_once() {
        // No device, no Premium.
        for (status, said) in [(404, "no active Spotify device"), (403, "Premium")] {
            let (p, _) = plugin();
            let mut h = linked().answer_fetch(
                "POST",
                "https://api.spotify.com/v1/me/player/next",
                status,
                "null",
            );
            press(&p, &mut h, MENU_NEXT);
            assert_eq!(h.notes.len(), 1);
            assert!(h.notes[0].1.contains(said), "{:?}", h.notes);
        }
        // A 401 asks Discord for a new token and tries once more, then gives up.
        let (p, _) = plugin();
        let mut h = linked().answer_fetch(
            "POST",
            "https://api.spotify.com/v1/me/player/next",
            401,
            "null",
        );
        press(&p, &mut h, MENU_NEXT);
        assert_eq!(h.fetch_calls.len(), 2);
        assert_eq!(h.notes.len(), 1);
        // No linked account.
        let (p, _) = plugin();
        let mut h = Rec::default().answer("GET", "/users/@me/connections", 200, "[]");
        press(&p, &mut h, MENU_NEXT);
        assert!(h.fetch_calls.is_empty());
        assert!(h.notes[0].1.contains("linked"));
    }

    #[test]
    fn it_wants_only_its_traffic_and_declares_its_entries() {
        let (p, _) = plugin();
        assert!(p.wants(&EventKind::Send { op: 3 }));
        assert!(!p.wants(&EventKind::Send { op: 4 }));
        assert!(p.wants(&EventKind::Ui {
            name: "channel_menu_action"
        }));
        assert!(!p.wants(&EventKind::Ui {
            name: "menu_action"
        }));
        assert_eq!(p.manifest().fetch, ["api.spotify.com"]);
        let ids: Vec<&str> = p.manifest().menu.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, [MENU_PREVIOUS, MENU_TOGGLE, MENU_NEXT]);
    }
}
