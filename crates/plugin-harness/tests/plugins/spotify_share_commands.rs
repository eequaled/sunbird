use phoenix_runtime::CommandOutcome;
use plugin_harness::{
   App,
   Change,
   scenario,
};

const TRACK_ID: &str = "abcdefghijklmnopqrstuv";
const ALBUM_ID: &str = "ABCDEFGHIJKLMNOPQRSTUV";
const ARTIST_ID: &str = "0123456789abcdefghijkl";

/// A Spotify activity after a game in the same session, with the album
/// and artist ids in its metadata.
const PLAYING: &str = r#"[
   {"name":"Some Game","type":0},
   {"name":"Spotify","type":2,"details":"A Song","state":"An Artist",
    "sync_id":"abcdefghijklmnopqrstuv",
    "metadata":{"album_id":"ABCDEFGHIJKLMNOPQRSTUV",
                "artist_ids":["0123456789abcdefghijkl"]}}
]"#;

/// The session reports no activities, as when playback stops.
const STOPPED: &str = "[]";

/// A Spotify activity whose end is long past, as a READY snapshot goes
/// stale on a build that sends no `SESSIONS_REPLACE`.
const EXPIRED: &str = r#"[
   {"name":"Spotify","type":2,"details":"A Song","state":"An Artist",
    "sync_id":"abcdefghijklmnopqrstuv","timestamps":{"start":1,"end":2},
    "metadata":{"album_id":"ABCDEFGHIJKLMNOPQRSTUV",
                "artist_ids":["0123456789abcdefghijkl"]}}
]"#;

/// A local track: a Spotify activity with no sync id.
const LOCAL: &str = r#"[
   {"name":"Spotify","type":2,"details":"A Local Song","state":"An Artist",
    "metadata":{"album_id":"ABCDEFGHIJKLMNOPQRSTUV",
                "artist_ids":["0123456789abcdefghijkl"]}}
]"#;

/// A sync id that is no Spotify id, so no link may be built from it.
const BAD_ID: &str = r#"[
   {"name":"Spotify","type":2,"details":"A Song","state":"An Artist",
    "sync_id":"../../artist/0123456789abcdefghijkl"}
]"#;

/// A track with neither album nor artist metadata anywhere.
const BARE: &str = r#"[
   {"name":"Spotify","type":2,"details":"A Song","state":"An Artist",
    "sync_id":"abcdefghijklmnopqrstuv"}
]"#;

/// Delivers `activities` as what READY's sessions hold, which every build
/// registers.
fn playing(app: &App, activities: &'static str) {
   app.change(Change::SessionsInReady { activities });
}

/// Replaces the sessions with `activities` playing, or says this build
/// has no `SESSIONS_REPLACE` event and the scenario stops there. A handler
/// that refuses the payload panics through [`App::change`] instead.
fn replaced(app: &App, activities: &'static str) -> bool {
   if !app.has_event("SESSIONS_REPLACE") {
      return false;
   }
   app.change(Change::SessionsReplace { activities });
   true
}

scenario!(shares_the_track_album_and_artist, |app| {
   playing(app, PLAYING);

   assert_eq!(
      app.command("track", ""),
      CommandOutcome::Send(format!("https://open.spotify.com/track/{TRACK_ID}"))
   );
   assert_eq!(
      app.command("album", ""),
      CommandOutcome::Send(format!("https://open.spotify.com/album/{ALBUM_ID}"))
   );
   assert_eq!(
      app.command("artist", ""),
      CommandOutcome::Send(format!("https://open.spotify.com/artist/{ARTIST_ID}"))
   );
});

scenario!(sends_the_message_ahead_of_the_link, |app| {
   playing(app, PLAYING);

   assert_eq!(
      app.command("track", "now playing:"),
      CommandOutcome::Send(format!(
         "now playing: https://open.spotify.com/track/{TRACK_ID}"
      ))
   );
});

scenario!(says_nothing_is_playing_without_a_spotify_activity, |app| {
   assert_eq!(app.command("track", ""), CommandOutcome::Nothing);
   assert_eq!(app.toasts(), ["You're not listening to any music."]);
});

scenario!(forgets_the_track_when_the_sessions_no_longer_play, |app| {
   if !replaced(app, PLAYING) {
      return;
   }
   assert_eq!(
      app.command("track", ""),
      CommandOutcome::Send(format!("https://open.spotify.com/track/{TRACK_ID}"))
   );
   assert!(replaced(app, STOPPED));

   assert_eq!(app.command("track", ""), CommandOutcome::Nothing);
   assert_eq!(app.toasts(), ["You're not listening to any music."]);
});

scenario!(says_nothing_is_playing_for_an_expired_snapshot, |app| {
   playing(app, EXPIRED);

   assert_eq!(app.command("track", ""), CommandOutcome::Nothing);
   assert_eq!(app.toasts(), ["You're not listening to any music."]);
});

scenario!(fails_to_find_a_local_track_on_spotify, |app| {
   playing(app, LOCAL);

   assert_eq!(app.command("track", ""), CommandOutcome::Nothing);
   assert_eq!(app.command("album", ""), CommandOutcome::Nothing);
   assert_eq!(app.toasts(), [
      "Failed to find the track on spotify.",
      "Failed to find the track on spotify."
   ]);
});

scenario!(refuses_a_sync_id_that_is_no_spotify_id, |app| {
   playing(app, BAD_ID);

   assert_eq!(app.command("track", ""), CommandOutcome::Nothing);
   assert_eq!(app.toasts(), ["Failed to find the track on spotify."]);
});

scenario!(says_when_the_album_or_artist_is_missing, |app| {
   playing(app, BARE);

   assert_eq!(
      app.command("track", ""),
      CommandOutcome::Send(format!("https://open.spotify.com/track/{TRACK_ID}"))
   );
   assert_eq!(app.command("album", ""), CommandOutcome::Nothing);
   assert_eq!(app.command("artist", ""), CommandOutcome::Nothing);
   assert_eq!(app.toasts(), [
      "Failed to find the album on spotify.",
      "Failed to find the artist on spotify."
   ]);
});
