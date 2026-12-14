use plugin_harness::{
   Change,
   scenario,
};

/// A Spotify id the panel turns into a track link.
const TRACK_ID: &str = "4uLU6hMCjMI75M1A2tKUQC";

/// A Spotify activity, after a game in the same session.
const PLAYING: &str = r#"[
   {"name":"Some Game","type":0},
   {"name":"Spotify","type":2,"details":"A Song","state":"An Artist",
    "sync_id":"4uLU6hMCjMI75M1A2tKUQC",
    "timestamps":{"start":0,"end":18446744073709551615}}
]"#;

scenario!(shows_a_track_from_ready_sessions, |app| {
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   let panel = app.panel().expect("READY's track is drawn");
   assert_eq!(panel.title, "A Song");
   assert_eq!(panel.subtitle, "An Artist");
   let progress = panel.progress.expect("timestamps draw progress");
   assert!(progress.value > 0.0 && progress.value < 1.0);
   assert_eq!(panel.buttons, ["Copy track link"]);
});

scenario!(copies_the_track_link, |app| {
   app.change(Change::SessionsInReady {
      activities: PLAYING,
   });

   app.press_panel_button(0);

   assert_eq!(app.copied(), [format!(
      "https://open.spotify.com/track/{TRACK_ID}"
   )]);
});

scenario!(does_not_offer_a_link_for_an_invalid_id, |app| {
   app.change(Change::SessionsInReady {
      activities: r#"[{"name":"Spotify","type":2,"details":"A Song","sync_id":"not-a-spotify-id"}]"#,
   });

   let panel = app.panel().expect("the Spotify activity is shown");
   assert_eq!(panel.title, "A Song");
   assert_eq!(panel.buttons, Vec::<String>::new());
});

scenario!(shows_and_clears_a_sessions_replace_track, |app| {
   app.change(Change::SignedIn);
   if !app.try_change(Change::SessionsReplace {
      activities: PLAYING,
   }) {
      return;
   }

   assert_eq!(app.panel().expect("track is drawn").title, "A Song");
   assert!(app.try_change(Change::SessionsReplace { activities: "[]" }));
   assert_eq!(app.panel(), None);
});

scenario!(clears_the_panel_when_a_track_expires, |app| {
   app.change(Change::SignedIn);
   if !app.try_change(Change::SessionsReplace {
      activities: r#"[{"name":"Spotify","type":2,"details":"An ended song","timestamps":{"start":1,"end":2}}]"#,
   }) {
      return;
   }

   assert_eq!(app.panel(), None);
});

scenario!(repeated_session_updates_keep_one_panel, |app| {
   app.change(Change::SignedIn);
   if !app.try_change(Change::SessionsReplace {
      activities: PLAYING,
   }) {
      return;
   }
   let updates = app.panel_updates();
   assert!(app.try_change(Change::SessionsReplace {
      activities: PLAYING,
   }));

   assert_eq!(app.panel().expect("track stays drawn").title, "A Song");
   assert_eq!(app.panel_updates(), updates);
});
