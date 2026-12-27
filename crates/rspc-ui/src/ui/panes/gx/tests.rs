use std::time::{Duration, Instant};

use crossbeam::channel::{Receiver, Sender};
use ratatui::{Terminal, backend::TestBackend, layout::Rect};
use rstest::rstest;

use super::*;
use crate::{
    mpd::commands::{
        Song, State,
        gx::{GxPick, GxRegion},
    },
    shared::events::ClientRequest,
    tests::fixtures::{client_request_channel, ctx},
};

type Requests = (Sender<ClientRequest>, Receiver<ClientRequest>);

fn pick(id: u32, batch: u32) -> GxPick {
    GxPick {
        id,
        batch,
        title: format!("Song {id}"),
        star: Some(id as usize * 7),
    }
}

fn session() -> GxSession {
    GxSession {
        ready: true,
        version: 3,
        picks: (0..10).map(|id| pick(id, id / 5)).collect(),
        ..GxSession::default()
    }
}

fn stars() -> GxStars {
    GxStars {
        version: 3,
        regions: [
            ("genre", "sound", ["jazz", "folk"]),
            ("released", "released", ["80s", "90s"]),
            ("plays", "plays", ["under 10k", "over 10k"]),
            ("listeners", "listeners", ["under 10k", "over 10k"]),
        ]
        .map(|(view, input, names)| {
            let region = |name: &str| GxRegion {
                name: name.into(),
                input: input.into(),
                text: name.into(),
            };
            (view.to_owned(), names.map(region).to_vec())
        })
        .into(),
        stars: (0..400)
            .map(|i: i32| {
                let side = if i % 2 == 0 { 500 } else { -500 };
                let (x, y) = (side + i * 37 % 300 - 150, side + i * 53 % 300 - 150);
                let heard = i32::from(i % 4 < 2);
                [x, y, heard, 1, i % 2, i / 200, i % 3 / 2, i % 7 / 4]
            })
            .collect(),
    }
}

fn pane(ctx: &mut Ctx) -> GxPane {
    ctx.supported_commands.insert("rspc_gx".into());
    let mut pane = GxPane::new(ctx);
    let any = |data| MpdQueryResult::Any(data);
    pane.on_query_finished(SESSION, any(Box::new(session())), true, ctx)
        .expect("session");
    pane.on_query_finished(STARS, any(Box::new(stars())), true, ctx)
        .expect("stars");
    pane
}

fn play(ctx: &mut Ctx, id: u32) {
    ctx.queue.push(Song {
        id,
        ..Song::default()
    });
    ctx.status.songid = Some(id);
    ctx.status.song = Some(0);
    ctx.status.state = State::Play;
}

fn draw(pane: &mut GxPane, (width, height): (u16, u16), ctx: &Ctx) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    terminal
        .draw(|frame| pane.render(frame, frame.area(), ctx).expect("render"))
        .expect("draw");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
        .collect()
}

fn commands(requests: &Requests) -> usize {
    requests
        .1
        .try_iter()
        .filter(|request| matches!(request, ClientRequest::Command(_)))
        .count()
}

#[rstest]
fn every_size_can_be_drawn(mut ctx: Ctx) {
    play(&mut ctx, 6);
    let mut pane = pane(&mut ctx);
    for width in [1, 2, 8, 20, 40, 73, 74, 100, 131, 132, 250] {
        for height in [1, 2, 3, 4, 8, 13, 22, 24, 30, 80] {
            draw(&mut pane, (width, height), &ctx);
        }
    }
}

#[rstest]
fn a_taller_window_shows_the_first_boxes_again(mut ctx: Ctx) {
    let mut pane = pane(&mut ctx);
    pane.act(&CommonAction::Bottom, &ctx);
    let top = |pane: &mut GxPane, height| draw(pane, (120, height), &ctx)[0].clone();
    assert!(!top(&mut pane, 6).contains("Map"));
    assert!(top(&mut pane, 30).contains("Map"));
}

#[rstest]
fn the_boxes_and_a_galaxy_without_text_are_shown(mut ctx: Ctx) {
    play(&mut ctx, 6);
    let mut pane = pane(&mut ctx);
    let lines = draw(&mut pane, (160, 40), &ctx);
    let text = lines.join("\n");
    for expected in [
        "Map             :  Genre",
        "Vibe            :  <Any>",
        "Released        :  <Any>",
        "Artist listeners:  <Any>",
        "Song heard      :  <Half>",
        "Artist heard    :  <Most>",
        "Songs           :  <5>",
        "Add to queue",
        "Endless         :  Off",
        "●",
    ] {
        assert!(
            text.contains(expected),
            "{expected:?} is missing in\n{text}"
        );
    }
    let galaxy = |lines: &[String]| -> String {
        let right = |line: &String| line.chars().skip(FORM as usize + 2).collect::<String>();
        lines.iter().map(right).collect()
    };
    assert!(!galaxy(&lines).contains(char::is_alphanumeric));

    pane.session.endless = true;
    pane.session.problem = Some("Only 3 more songs fit what you typed.".into());
    let lines = draw(&mut pane, (160, 40), &ctx);
    assert!(lines.join("\n").contains("Endless         :  On"));
    assert!(galaxy(&lines).contains("Only 3 more songs fit"));
}

#[rstest]
fn a_problem_is_told_when_its_answer_arrives(mut ctx: Ctx, client_request_channel: Requests) {
    ctx.client_request_sender = client_request_channel.0.clone();
    let mut pane = pane(&mut ctx);
    let answer = |pane: &mut GxPane, text: &str| {
        let session = GxSession {
            inputs: [("released".to_owned(), text.to_owned())].into(),
            ..GxSession::default()
        };
        let data = MpdQueryResult::Any(Box::new(session));
        pane.on_query_finished(SESSION, data, true, &ctx)
            .expect("session");
    };
    pane.set("released", "never", &ctx);
    // This one was on its way before the change.
    answer(&mut pane, "2020");
    assert!(pane.changed.is_some());
    answer(&mut pane, "never");
    assert!(pane.changed.is_none());
}

#[rstest]
fn names_can_be_clicked_while_nothing_moves(mut ctx: Ctx, client_request_channel: Requests) {
    ctx.client_request_sender = client_request_channel.0.clone();
    let mut pane = pane(&mut ctx);
    for (name, expected) in [("jazz", "jazz"), ("folk", "jazz, folk"), ("jazz", "folk")] {
        let rows = draw(&mut pane, (160, 40), &ctx);
        let (x, y) = (rows.iter().enumerate())
            .find_map(|(y, row)| {
                // Not the one in the box.
                let x = row[..row.rfind(name)?].chars().count();
                (x > usize::from(FORM)).then_some((x as u16, y as u16))
            })
            .expect("a name next to the galaxy");
        let kind = MouseEventKind::LeftClick;
        pane.handle_mouse_event(MouseEvent { x, y, kind }, &ctx)
            .expect("click");
        assert_eq!(pane.session.inputs["sound"], expected);
    }
    play(&mut ctx, 6);
    let text = draw(&mut pane, (160, 40), &ctx).join("\n");
    assert!(!text.contains("jazz"));
}

#[rstest]
fn a_click_next_to_stars_plays_a_song_from_there(mut ctx: Ctx, client_request_channel: Requests) {
    ctx.client_request_sender = client_request_channel.0.clone();
    let mut pane = pane(&mut ctx);
    play(&mut ctx, 6);
    draw(&mut pane, (160, 40), &ctx);
    commands(&client_request_channel);
    let mut regions = std::collections::HashSet::new();
    for y in 0..40 {
        for x in 0..160 {
            let region = pane.map.region_at((x, y).into()).map(ToOwned::to_owned);
            // The form comes first.
            assert!(region.is_none() || x > FORM);
            let sent = usize::from(region.is_some());
            if x > FORM {
                for (kind, sent) in [
                    (MouseEventKind::LeftClick, sent),
                    (MouseEventKind::DoubleClick, 0),
                ] {
                    pane.handle_mouse_event(MouseEvent { x, y, kind }, &ctx)
                        .expect("click");
                    assert_eq!(commands(&client_request_channel), sent);
                }
            }
            regions.insert(region);
        }
    }
    let regions: Vec<_> = ["jazz", "folk"]
        .map(|name| regions.remove(&Some(name.into())))
        .into();
    assert_eq!(regions, [true, true]);
    // Far from all stars nothing happens.
    assert_eq!(pane.map.region_at((FORM + 3, 0).into()), None);
}

#[rstest]
fn a_range_is_typed_into_one_box(mut ctx: Ctx, client_request_channel: Requests) {
    ctx.client_request_sender = client_request_channel.0.clone();
    let mut pane = pane(&mut ctx);
    pane.act(&CommonAction::Down, &ctx);
    for text in ["1990-2005", "1990-", "-2005", ""] {
        pane.activate(&ctx);
        let buffer = pane.form.buffer().expect("a box");
        assert!(ctx.input.is_active(buffer) && pane.owns_input_buffer(buffer));
        ctx.input.set_buffer(format!(" {text} "), buffer);
        pane.handle_insert_mode(InputResultEvent::Confirm, &mut ctx)
            .expect("confirm");
        ctx.input.normal_mode();
        assert_eq!(pane.session.inputs["released"], text);

        pane.form.fill(&ctx, &pane.session);
        let line = draw(&mut pane, (120, 30), &ctx)[3].clone();
        let shown: String = line.chars().skip(19).take(17).collect();
        let expected = if text.is_empty() { "<Any>" } else { text };
        assert_eq!(shown.trim_end(), expected);
    }
    assert!(!pane.act(&CommonAction::Right, &ctx));
}

#[rstest]
fn the_galaxy_can_show_other_things(mut ctx: Ctx) {
    let mut pane = pane(&mut ctx);
    pane.act(&CommonAction::Top, &ctx);
    let mut seen = Vec::new();
    for name in ["Genre", "Released", "Song plays", "Artist listeners"] {
        let mut terminal = Terminal::new(TestBackend::new(160, 40)).expect("terminal");
        terminal
            .draw(|frame| pane.render(frame, frame.area(), &ctx).expect("render"))
            .expect("draw");
        let buffer = terminal.backend().buffer().clone();
        let row: String = (0..FORM).map(|x| buffer[(x, 0)].symbol()).collect();
        assert_eq!(row.trim(), format!("Map             :  {name}"));
        assert!(!seen.contains(&buffer), "{name}");
        seen.push(buffer);
        pane.activate(&ctx);
    }
    assert_eq!(pane.view, View::Genre);
    assert!(pane.act(&CommonAction::Left, &ctx));
    assert_eq!(pane.view, View::Listeners);
    assert!(pane.act(&CommonAction::Right, &ctx));
    assert_eq!(pane.view, View::Genre);
}

#[rstest]
fn names_of_other_views_fill_their_boxes(mut ctx: Ctx, client_request_channel: Requests) {
    ctx.client_request_sender = client_request_channel.0.clone();
    let mut pane = pane(&mut ctx);
    pane.view = View::Released;
    draw(&mut pane, (160, 40), &ctx);
    // The stars fly to their places first, and names wait for that.
    assert!(pane.map.name_at((100, 20).into()).is_none());
    std::thread::sleep(Duration::from_millis(750));
    for expected in ["90s", ""] {
        let rows = draw(&mut pane, (160, 40), &ctx);
        let (x, y) = (rows.iter().enumerate())
            .find_map(|(y, row)| {
                let x = row[..row.rfind("90s")?].chars().count();
                (x > usize::from(FORM)).then_some((x as u16, y as u16))
            })
            .expect("a name next to the galaxy");
        let kind = MouseEventKind::LeftClick;
        pane.handle_mouse_event(MouseEvent { x, y, kind }, &ctx)
            .expect("click");
        assert_eq!(pane.session.inputs["released"], expected);
        assert!(!pane.session.inputs.contains_key("sound"));
    }
}

#[rstest]
fn reset_clears_all_fields_and_preserves_playback_settings(
    mut ctx: Ctx,
    client_request_channel: Requests,
) {
    ctx.client_request_sender = client_request_channel.0.clone();
    let mut pane = pane(&mut ctx);
    pane.session.endless = true;
    for name in [
        "sound",
        "released",
        "plays",
        "listeners",
        "heard",
        "known",
        "songs",
    ] {
        pane.session.inputs.insert(name.into(), "test".into());
    }
    commands(&client_request_channel);
    pane.reset(&ctx);
    assert_eq!(commands(&client_request_channel), 7);
    assert!(pane.session.inputs.values().all(String::is_empty));
    assert!(pane.session.endless);
    assert_eq!(pane.session.picks.len(), 10);
}

#[rstest]
fn buttons_add_songs_and_switch_the_endless_queue(mut ctx: Ctx, client_request_channel: Requests) {
    ctx.client_request_sender = client_request_channel.0.clone();
    let mut pane = pane(&mut ctx);
    commands(&client_request_channel);
    pane.act(&CommonAction::Bottom, &ctx);
    for (row, sent) in [(Action::Reset, 0), (Action::Endless, 1), (Action::Add, 1)] {
        assert!(matches!(pane.form.focused(), Row::Button(action) if *action == row));
        pane.activate(&ctx);
        assert_eq!(commands(&client_request_channel), sent);
        pane.act(&CommonAction::Up, &ctx);
    }
}

#[rstest]
fn other_servers_get_an_explanation(ctx: Ctx, client_request_channel: Requests) {
    let mut pane = GxPane::new(&ctx);
    let text = draw(&mut pane, (100, 20), &ctx).join("\n");
    assert!(text.contains("GX needs the rspc player"));
    pane.before_show(&ctx).expect("show");
    assert!(client_request_channel.1.is_empty());
}

#[rstest]
fn boxes_are_sent_when_typing_ends(mut ctx: Ctx, client_request_channel: Requests) {
    ctx.client_request_sender = client_request_channel.0.clone();
    let mut pane = pane(&mut ctx);
    commands(&client_request_channel);
    pane.activate(&ctx);
    let buffer = pane.form.buffer().expect("a box");
    assert!(ctx.input.is_active(buffer) && pane.owns_input_buffer(buffer));
    ctx.input.set_buffer(" jazz ".into(), buffer);

    // News from the player must not replace what is being typed.
    pane.on_query_finished(
        SESSION,
        MpdQueryResult::Any(Box::new(session())),
        true,
        &ctx,
    )
    .expect("session");
    assert_eq!(ctx.input.value(buffer), " jazz ");
    assert_eq!(commands(&client_request_channel), 0);

    pane.handle_insert_mode(InputResultEvent::Confirm, &mut ctx)
        .expect("confirm");
    ctx.input.normal_mode();
    assert_eq!(pane.session.inputs["sound"], "jazz");
    assert_eq!(commands(&client_request_channel), 1);

    // The same text again is not news.
    pane.activate(&ctx);
    pane.handle_insert_mode(InputResultEvent::Cancel, &mut ctx)
        .expect("cancel");
    ctx.input.normal_mode();
    assert_eq!(commands(&client_request_channel), 0);
}

/// Draws the galaxy without the pane. Returns when it wants to be drawn again
/// and its lines.
fn draw_map(
    map: &mut Map,
    size: (u16, u16),
    now: Instant,
    lively: bool,
) -> (Option<Duration>, Vec<String>) {
    draw_session(map, &session(), size, now, lively)
}

fn draw_session(
    map: &mut Map,
    session: &GxSession,
    (width, height): (u16, u16),
    now: Instant,
    lively: bool,
) -> (Option<Duration>, Vec<String>) {
    let batch: Vec<_> = session.picks.iter().take(5).collect();
    let look = Look::new(&crate::config::theme::UiConfig::default());
    let area = Rect::new(0, 0, width, height);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    let again = map.render(
        area,
        &mut buf,
        &Scene {
            session,
            batch: &batch,
            playing: Some(1),
            lively,
            speed: 1.0,
            view: View::default(),
            look: &look,
            now,
        },
    );
    let line = |y| (0..width).map(|x| buf[(x, y)].symbol()).collect();
    (again, (0..height).map(line).collect())
}

#[test]
fn small_libraries_have_a_galaxy_too() {
    let mut map = Map::new();
    let nameless = GxStars {
        regions: std::collections::HashMap::new(),
        ..stars()
    };
    let one = GxStars {
        stars: stars().stars[..1].to_vec(),
        ..stars()
    };
    let now = Instant::now();
    for stars in [stars(), nameless, one, GxStars::default()] {
        map.load(stars);
        for size in [(100, 30), (20, 4), (21, 9)] {
            draw_map(&mut map, size, now, true);
        }
    }
}

#[test]
fn the_visible_marker_wins_over_a_crowd_at_every_angle() {
    let mut data = stars();
    for star in &mut data.stars {
        star[4] = 0;
    }
    // All neighboring stars have the other genre.
    data.stars[7][4] = 1;
    let mut map = Map::new();
    map.load(data);
    let start = Instant::now();
    let mut positions = std::collections::HashSet::new();
    for step in 0..108 {
        let now = start + Duration::from_millis(step * 500);
        let (_, lines) = draw_map(&mut map, (60, 18), now, true);
        assert_eq!(lines.concat().matches('●').count(), 1);
        for (y, line) in lines.iter().enumerate() {
            if let Some(x) = line.chars().position(|c| c == '●') {
                positions.insert((x, y));
                let at = ratatui::layout::Position::new(x as u16, y as u16);
                assert_eq!(map.region_at(at), Some("folk"));
            }
        }
    }
    assert!(positions.len() > 10);
}

#[test]
fn hidden_or_replaced_maps_drop_click_targets() {
    let mut map = Map::new();
    map.load(stars());
    let now = Instant::now();
    draw_map(&mut map, (80, 30), now, false);
    let label = Rect::new(0, 0, 80, 30)
        .positions()
        .find(|at| map.name_at(*at).is_some())
        .expect("visible label");
    draw_map(&mut map, (80, 3), now, false);
    assert!(
        Rect::new(0, 0, 80, 3)
            .positions()
            .all(|at| map.region_at(at).is_none())
    );
    draw_map(&mut map, (80, 30), now, false);
    map.load(GxStars::default());
    assert!(map.name_at(label).is_none());
}

#[test]
fn only_music_turns_the_galaxy() {
    let mut map = Map::new();
    map.load(stars());
    let start = Instant::now();
    let mut render = |after, lively| {
        let now = start + Duration::from_secs(after);
        draw_map(&mut map, (80, 30), now, lively)
    };
    let (again, first) = render(0, true);
    assert!(again.is_some());
    render(1, true);
    let (_, later) = render(2, true);
    assert_ne!(first, later);
    let (again, paused) = render(3, false);
    assert!(again.is_none());
    assert_eq!(render(60, false).1, paused);
}

#[test]
fn dust_gathers_until_there_is_a_map() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut map = Map::new();
    let mut nothing = GxSession::default();
    let (again, first) = draw_session(&mut map, &nothing, (80, 30), at(0), false);
    assert!(again.is_some());
    let (_, later) = draw_session(&mut map, &nothing, (80, 30), at(900), false);
    assert_ne!(first, later);
    // Nobody can click on dust.
    assert_eq!(map.region_at((40, 15).into()), None);

    // The songs take over from there, and then it rests.
    map.load(stars());
    let (again, _) = draw_map(&mut map, (80, 30), at(1000), false);
    assert!(again.is_some());
    let mut rest = |ms| draw_map(&mut map, (80, 30), at(ms), false).0.is_none();
    let steps: Vec<bool> = (0..100).map(|step| rest(1100 + step * 50)).collect();
    assert!(steps.ends_with(&[true]));

    // There is nothing to wait for when it went wrong.
    let mut map = Map::new();
    draw_session(&mut map, &nothing, (80, 30), at(0), false);
    nothing.problem = Some("no songs".into());
    let (again, lines) = draw_session(&mut map, &nothing, (80, 30), at(100), false);
    assert!(again.is_none());
    assert!(lines[15].contains("no songs"));
    assert!(
        !lines
            .concat()
            .contains(|c| ('\u{2801}'..='\u{28ff}').contains(&c))
    );
}

#[test]
fn a_search_moves_the_galaxy_until_it_is_over() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let searching = GxSession {
        busy: true,
        ..session()
    };
    for lively in [false, true] {
        let mut map = Map::new();
        map.load(stars());
        let usual = draw_map(&mut map, (80, 30), at(0), lively).0;
        let mut pictures = Vec::new();
        for step in 1..20 {
            let now = at(step * 50);
            let (again, lines) = draw_session(&mut map, &searching, (80, 30), now, lively);
            assert!(again.is_some());
            // Nothing needs to be said about it.
            assert!(!lines.concat().contains(char::is_alphabetic));
            pictures.push(lines);
        }
        assert_ne!(pictures[8], pictures[18]);
        // It slows down first.
        let mut after = |ms| draw_map(&mut map, (80, 30), at(ms), lively).0;
        assert!(after(1000).is_some());
        let last = (21..100).map(|step| after(step * 50)).last();
        assert_eq!(last, Some(usual));
    }
}

#[test]
fn a_moving_map_has_one_timer() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let (fast, slow) = (Duration::from_millis(33), Duration::from_millis(100));
    let mut next = None;
    assert!(wake(&mut next, at(0), slow));
    // Keys and the clock draw the map as well.
    assert!(!wake(&mut next, at(10), slow));
    assert!(!wake(&mut next, at(99), slow));
    assert!(wake(&mut next, at(100), slow));
    // Flying stars cannot wait that long, and the older timer changes nothing.
    assert!(wake(&mut next, at(110), fast));
    assert!(wake(&mut next, at(143), slow));
    assert!(!wake(&mut next, at(200), slow));
    assert!(wake(&mut next, at(243), slow));
}

/// Compare release builds with a fixed camera path and terminal size.
#[test]
#[ignore = "manual release performance measurement"]
fn measure_galaxy_frames() {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut data = stars();
    data.stars = data
        .stars
        .into_iter()
        .cycle()
        .take(10_000)
        .enumerate()
        .map(|(i, mut s)| {
            s[0] += i32::try_from(i * 17 % 713).expect("a small number") - 356;
            s[1] += i32::try_from(i * 79 % 619).expect("a small number") - 309;
            s
        })
        .collect();
    let mut map = Map::new();
    map.load(data);
    let area = Rect::new(0, 0, 200, 60);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    let mut look = Look::new(&crate::config::theme::UiConfig::default());
    look.background = Some(ratatui::style::Color::Rgb(16, 16, 16));
    look.bright = ratatui::style::Color::Rgb(255, 255, 255);
    let start = Instant::now();
    for busy in [false, true] {
        let session = GxSession { busy, ..session() };
        let batch: Vec<_> = session.picks.iter().take(5).collect();
        let mut digest = DefaultHasher::new();
        let mut times = Vec::new();
        for i in 0..220 {
            let now = start + Duration::from_millis((if busy { 220 } else { 0 } + i) * 50);
            let scene = Scene {
                session: &session,
                batch: &batch,
                playing: Some(1),
                lively: true,
                speed: 1.0,
                view: View::Genre,
                look: &look,
                now,
            };
            buf.reset();
            let before = Instant::now();
            map.render(area, &mut buf, &scene);
            times.push(before.elapsed().as_micros());
            if i % 10 == 0 {
                buf.content.hash(&mut digest);
            }
        }
        times.sort_unstable();
        eprintln!(
            "10k stars busy={busy} median={}us p95={}us digest={:x}",
            times[110],
            times[209],
            digest.finish()
        );
    }
}

#[rstest]
fn the_config_sets_the_first_view_and_the_number_of_songs(mut ctx: Ctx) {
    let file: crate::config::ConfigFile = ron::from_str(
        "(gx: (songs: 12, view: Released, rotation_speed: 0, listening_history: false))",
    )
    .expect("a valid config");
    std::sync::Arc::make_mut(&mut ctx.config).gx = file.gx;
    play(&mut ctx, 6);
    let mut pane = pane(&mut ctx);
    let text = draw(&mut pane, (160, 40), &ctx).join("\n");
    assert!(text.contains("Map             :  Released"), "{text}");
    assert!(text.contains("Songs           :  <12>"), "{text}");
    // Once the stars have come together, nothing moves.
    std::thread::sleep(Duration::from_millis(900));
    draw(&mut pane, (160, 40), &ctx);
    pane.next = None;
    draw(&mut pane, (160, 40), &ctx);
    assert!(
        pane.next.is_none(),
        "a galaxy that stands still is drawn again"
    );
}
