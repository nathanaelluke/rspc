#![allow(clippy::unwrap_used)]

use std::{
    collections::HashMap,
    sync::{
        LazyLock,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use rstest::{fixture, rstest};

use crate::{
    MpdQueryResult,
    ctx::Ctx,
    mpd::commands::Song,
    tests::fixtures::ctx,
    ui::{
        browser::BrowserPane,
        dir_or_song::DirOrSong,
        panes::{
            Pane,
            playlists::{FETCH_DATA, INIT, PlaylistsPane, REINIT, Refreshed},
        },
    },
};

mod sorting {
    use super::*;
    use crate::{
        config::sort_mode::{SongSort, SongSortKey},
        shared::{
            events::{AppEvent, ClientRequest, WorkRequest},
            mpd_client_ext::MpdDelete,
        },
        tests::fixtures::{app_event_channel, client_request_channel, work_request_channel},
        ui::{
            browser::MoveDirection,
            dirstack::{DirStack, DirStackItem, Path},
        },
    };
    use crossbeam::channel::{Receiver, Sender};

    fn row(name: &str, added: i64) -> DirOrSong {
        let mut song = song(name);
        song.metadata.insert("title".into(), name.into());
        song.added = chrono::DateTime::from_timestamp(added, 0);
        DirOrSong::Song(song)
    }

    #[rstest]
    fn deleting_multiple_sorted_songs_removes_only_the_marked_songs(ctx: Ctx) {
        let mut screen = PlaylistsPane::new();
        screen.stack = DirStack::new(vec![dir("Mix")]);
        let original = vec![row("Zulu", 10), row("Middle", 20), row("Alpha", 30)];
        screen.stack.insert("Mix".into(), original.clone());
        screen.stack.enter();
        screen.change_sort(Some(SongSortKey::Title), &ctx).unwrap();
        screen.stack.current_mut().state.mark(0);
        screen.stack.current_mut().state.mark(2);

        let mut remaining = original;
        // The client executes positional deletions from last to first.
        for deletion in screen.delete_items(false).into_iter().rev() {
            let MpdDelete::SongInPlaylist { range, .. } = deletion else {
                panic!("expected a song deletion");
            };
            remaining.remove(range.start);
        }
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].as_path(), "Middle");
    }

    #[rstest]
    fn sorting_is_per_playlist_and_keeps_backend_positions_without_sending_mutations(
        app_event_channel: (Sender<AppEvent>, Receiver<AppEvent>),
        work_request_channel: (Sender<WorkRequest>, Receiver<WorkRequest>),
        client_request_channel: (Sender<ClientRequest>, Receiver<ClientRequest>),
    ) {
        let ctx = ctx(
            app_event_channel,
            work_request_channel,
            client_request_channel.clone(),
        );
        let mut screen = PlaylistsPane::new();
        screen.stack = DirStack::new(vec![dir("First"), dir("Second")]);
        screen.stack.insert(
            Path::new().join("First"),
            vec![row("Zulu", 10), row("Alpha", 20)],
        );
        screen.stack.insert(
            Path::new().join("Second"),
            vec![row("Old", 100), row("New", 200)],
        );
        screen.stack.enter();
        screen.change_sort(Some(SongSortKey::Title), &ctx).unwrap();
        assert_eq!(screen.stack.current().items[0].as_path(), "Alpha");
        screen.stack.current_mut().select_idx(0, 0);
        let delete = screen.delete_items(false);
        match delete.as_slice() {
            [MpdDelete::SongInPlaylist { playlist, range }] => {
                assert_eq!(playlist.as_ref(), "First");
                assert_eq!(range.start, 1);
                assert_eq!(range.end, None);
            }
            other => panic!("expected one playlist deletion, got {other:?}"),
        }
        screen.move_selected(MoveDirection::Down, &ctx).unwrap();
        screen.stack.leave();
        screen.stack.current_mut().select_idx(1, 0);
        screen.stack.enter();
        screen.change_sort(Some(SongSortKey::Recent), &ctx).unwrap();
        assert_eq!(screen.stack.current().items[0].as_path(), "New");
        assert_eq!(
            ctx.collection_sorts.borrow().get("playlist:First"),
            SongSort::new(SongSortKey::Title)
        );
        assert_eq!(
            ctx.collection_sorts.borrow().get("playlist:Second"),
            SongSort::new(SongSortKey::Recent)
        );
        screen.stack.leave();
        screen.stack.current_mut().select_idx(0, 0);
        screen.restore_sort(&ctx);
        assert_eq!(screen.stack.next().unwrap().items[0].as_path(), "Alpha");
        screen.stack.enter();
        screen.change_sort(None, &ctx).unwrap();
        assert_eq!(screen.stack.current().items[0].as_path(), "Zulu");
        screen
            .change_sort(Some(SongSortKey::Original), &ctx)
            .unwrap();
        assert_eq!(screen.stack.current().items[0].as_path(), "Zulu");
        assert!(!screen.stack.current().has_sort());
        assert!(
            client_request_channel.1.try_recv().is_err(),
            "view sorting must not send playlist changes"
        );
    }
}

mod on_idle_event {
    use crossbeam::channel::{Receiver, Sender};

    use super::*;
    use crate::{
        ctx::Ctx,
        shared::{
            events::{AppEvent, ClientRequest, WorkRequest},
            mpd_query::MpdQueryResult,
        },
        tests::fixtures::{app_event_channel, client_request_channel, work_request_channel},
        ui::{
            dirstack::DirStackItem,
            panes::playlists::{FETCH_DATA, INIT, REINIT},
        },
    };

    #[rstest]
    fn refresh_handles_an_empty_library_and_the_first_playlist(
        mut screen: PlaylistsPane,
        ctx: Ctx,
    ) {
        screen
            .on_query_finished(REINIT, playlists(&["New"]), true, &ctx)
            .unwrap();
        assert_eq!(screen.stack.current().selected(), Some(&dir("New")));
        screen.stack.enter();
        screen
            .on_query_finished(REINIT, playlists(&[]), true, &ctx)
            .unwrap();
        assert!(screen.stack.path().is_empty());
        assert!(screen.stack.current().is_empty());
    }

    #[rstest]
    #[case::same_name(1, &["pl2", "pl4"], 0)]
    #[case::same_index_when_removed(2, &["pl1", "pl2", "pl4"], 2)]
    #[case::last_when_last_was_removed(3, &["pl1", "pl2"], 1)]
    #[case::first_when_first_was_removed(0, &["pl3", "pl4"], 0)]
    fn keeps_the_selected_playlist(
        mut screen: PlaylistsPane,
        ctx: Ctx,
        #[case] selected: usize,
        #[case] refreshed: &[&str],
        #[case] expected: usize,
    ) {
        let initial = playlists(&["pl1", "pl2", "pl3", "pl4"]);
        screen.on_query_finished(INIT, initial, true, &ctx).unwrap();
        screen.stack.current_mut().select_idx(selected, 0);

        screen
            .on_query_finished(REINIT, playlists(refreshed), true, &ctx)
            .unwrap();

        let current = screen.stack.current();
        assert_eq!(
            current.items,
            refreshed.iter().map(|name| dir(name)).collect::<Vec<_>>()
        );
        assert_eq!(current.selected_with_idx().unwrap().0, expected);
    }

    /// "pl3" is open when the playlists change.
    #[rstest]
    #[case::same_song(2, ("pl2 pl3 pl4", "s2 s3 s4"), ("pl3", "s3"))]
    #[case::last_song(2, ("pl1 pl2 pl3 pl4", "s1 s2"), ("pl3", "s2"))]
    #[case::moved_to_the_start(2, ("pl1 pl2 pl3 pl4", "s3 s4"), ("pl3", "s3"))]
    #[case::same_song_index(1, ("pl1 pl2 pl3 pl4", "s1 s3 s4"), ("pl3", "s3"))]
    #[case::same_playlist_index(1, ("pl1 pl2 pl4", "s1 s3 s4"), ("pl4", "s3"))]
    fn keeps_the_selected_song(
        mut screen: PlaylistsPane,
        app_event_channel: (Sender<AppEvent>, Receiver<AppEvent>),
        work_request_channel: (Sender<WorkRequest>, Receiver<WorkRequest>),
        client_request_channel: (Sender<ClientRequest>, Receiver<ClientRequest>),
        #[case] selected: usize,
        #[case] (refreshed, refreshed_songs): (&str, &str),
        #[case] (expected_playlist, expected_song): (&str, &str),
    ) {
        let requests = client_request_channel.1.clone();
        let ctx = ctx(
            app_event_channel,
            work_request_channel,
            client_request_channel,
        );
        let initial = playlists(&["pl1", "pl2", "pl3", "pl4"]);
        screen.on_query_finished(INIT, initial, true, &ctx).unwrap();
        screen.stack.current_mut().select_idx(2, 0);
        screen.stack_mut().enter();
        let songs = MpdQueryResult::DirOrSong {
            data: ["s1", "s2", "s3", "s4"]
                .map(|name| DirOrSong::Song(song(name)))
                .into(),
            path: Some("pl3".into()),
        };
        screen
            .on_query_finished(FETCH_DATA, songs, true, &ctx)
            .unwrap();
        screen.stack.current_mut().select_idx(selected, 0);
        while requests.try_recv().is_ok() {}

        let refreshed: Vec<_> = refreshed.split(' ').collect();
        let songs: Vec<_> = refreshed_songs.split(' ').map(song).collect();
        screen
            .on_query_finished(REINIT, playlists(&refreshed), true, &ctx)
            .unwrap();
        // The screen stays as it was until the songs are there.
        assert_eq!(screen.stack.current().items.len(), 4);
        assert!(matches!(
            requests.try_recv(),
            Ok(ClientRequest::Query(query)) if query.id == REINIT
        ));
        let answer = open_playlist(&refreshed, expected_playlist, songs, 0);
        screen
            .on_query_finished(REINIT, answer, true, &ctx)
            .unwrap();

        assert_eq!(
            screen.stack.previous().and_then(|p| p.selected()),
            Some(&dir(expected_playlist))
        );
        assert_eq!(
            screen.stack.current().selected().unwrap().as_path(),
            expected_song
        );
    }
}

mod moving {
    use super::*;
    use crate::{
        shared::events::{AppEvent, ClientRequest, WorkRequest},
        tests::fixtures::{app_event_channel, client_request_channel, work_request_channel},
        ui::{browser::MoveDirection, dirstack::DirStackItem},
    };
    use crossbeam::channel::{Receiver, Sender};

    const SONGS: [&str; 5] = ["a", "b", "c", "d", "e"];

    fn open(ctx: &Ctx) -> PlaylistsPane {
        let mut screen = PlaylistsPane::new();
        screen
            .on_query_finished(INIT, playlists(&["list"]), true, ctx)
            .unwrap();
        screen.stack_mut().enter();
        let songs = MpdQueryResult::DirOrSong {
            data: SONGS.map(|name| DirOrSong::Song(song(name))).into(),
            path: Some("list".into()),
        };
        screen
            .on_query_finished(FETCH_DATA, songs, true, ctx)
            .unwrap();
        screen.stack.current_mut().select_idx(0, 0);
        screen
    }
    fn order(screen: &PlaylistsPane) -> String {
        (screen.stack.current().items.iter())
            .map(DirStackItem::as_path)
            .collect()
    }

    #[rstest]
    fn an_older_order_does_not_undo_a_newer_move(
        app_event_channel: (Sender<AppEvent>, Receiver<AppEvent>),
        work_request_channel: (Sender<WorkRequest>, Receiver<WorkRequest>),
        client_request_channel: (Sender<ClientRequest>, Receiver<ClientRequest>),
    ) {
        let requests = client_request_channel.1.clone();
        let ctx = ctx(
            app_event_channel,
            work_request_channel,
            client_request_channel,
        );
        let mut screen = open(&ctx);
        while requests.try_recv().is_ok() {}
        // Nobody answers, and yet neither move waits.
        screen.move_selected(MoveDirection::Down, &ctx).unwrap();
        screen.move_selected(MoveDirection::Down, &ctx).unwrap();
        assert_eq!(order(&screen), "bcade");
        assert_eq!(requests.try_iter().count(), 2);

        let after_one = ["b", "a", "c", "d", "e"].map(song).into();
        screen
            .on_query_finished(
                REINIT,
                open_playlist(&["list"], "list", after_one, 1),
                true,
                &ctx,
            )
            .unwrap();
        assert_eq!(order(&screen), "bcade");
        assert_eq!(requests.try_iter().count(), 1, "asks for the new order");

        let after_both = ["b", "c", "a", "d", "e"].map(song).into();
        screen
            .on_query_finished(
                REINIT,
                open_playlist(&["list"], "list", after_both, 2),
                true,
                &ctx,
            )
            .unwrap();
        assert_eq!(order(&screen), "bcade");
        assert_eq!(screen.stack.current().selected().unwrap().as_path(), "a");
        assert_eq!(requests.try_iter().count(), 0);
    }

    #[rstest]
    #[case(MoveDirection::Up, "bcaed", [0, 1, 3])]
    #[case(MoveDirection::Down, "adbce", [2, 3, 5])]
    fn marked_songs_move_with_their_marks(
        ctx: Ctx,
        #[case] direction: MoveDirection,
        #[case] expected: &str,
        #[case] marks: [usize; 3],
    ) {
        let mut screen = open(&ctx);
        let marked = match direction {
            MoveDirection::Up => vec![1, 2, 4],
            MoveDirection::Down => vec![1, 2],
        };
        let count = marked.len();
        *screen.stack.current_mut().marked_mut() = marked.into_iter().collect();
        screen.move_selected(direction, &ctx).unwrap();
        assert_eq!(order(&screen), expected);
        assert_eq!(
            (screen.stack.current().marked().iter().copied()).collect::<Vec<_>>(),
            marks[..count]
        );
    }
}

fn playlists(names: &[&str]) -> MpdQueryResult {
    MpdQueryResult::DirOrSong {
        data: names.iter().map(|name| dir(name)).collect(),
        path: None,
    }
}

fn open_playlist(names: &[&str], path: &str, songs: Vec<Song>, moves: u64) -> MpdQueryResult {
    MpdQueryResult::Any(Box::new(Refreshed {
        playlists: names.iter().map(|name| dir(name)).collect(),
        path: path.into(),
        songs,
        moves,
    }))
}

static LAST_ID: AtomicU32 = AtomicU32::new(1);
static NOW: LazyLock<chrono::DateTime<chrono::Utc>> = LazyLock::new(chrono::Utc::now);

pub fn new_id() -> u32 {
    LAST_ID.fetch_add(1, Ordering::Relaxed)
}
fn song(name: &str) -> Song {
    Song {
        id: new_id(),
        file: name.to_string(),
        duration: Some(Duration::from_secs(1)),
        metadata: HashMap::new(),
        last_modified: *NOW,
        added: None,
    }
}

fn dir(name: &str) -> DirOrSong {
    DirOrSong::Dir {
        name: name.to_string(),
        full_path: name.to_string(),
        last_modified: *NOW,
        playlist: false,
    }
}

#[fixture]
fn screen(ctx: Ctx) -> PlaylistsPane {
    let mut screen = PlaylistsPane::new();
    screen.before_show(&ctx).unwrap();
    screen
}
