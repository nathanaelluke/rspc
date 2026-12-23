use std::time::{Duration, Instant};

use crossbeam::channel::{Receiver, Sender};
use ratatui::{Terminal, backend::TestBackend, layout::Rect};
use rstest::rstest;

use super::*;
use crate::{
    mpd::commands::{
        Song, State,
        gx::{GxPick, GxScales},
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
        on: true,
        ready: true,
        version: 3,
        picks: (0..10).map(|id| pick(id, id / 5)).collect(),
        ..GxSession::default()
    }
}

fn stars() -> GxStars {
    GxStars {
        version: 3,
        labels: vec![("jazz".into(), -500, -500), ("folk".into(), 500, 500)],
        stars: (0..400)
            .map(|i: i32| {
                let side = if i % 2 == 0 { 500 } else { -500 };
                let (x, y) = (side + i * 37 % 300 - 150, side + i * 53 % 300 - 150);
                let heard = i32::from(i % 4 < 2);
                let time = if heard == 1 { i * 2 } else { -1 };
                [x, y, heard, 1, i * 2, 1000 - i, -1, time]
            })
            .collect(),
        scales: GxScales {
            released: vec![1960, 1980, 2000, 2010, 2024],
            plays: vec![1_000, 50_000, 1_000_000, 20_000_000, 3_000_000_000],
            ..GxScales::default()
        },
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
fn the_map_the_boxes_and_the_playing_song_are_shown(mut ctx: Ctx) {
    play(&mut ctx, 6);
    let mut pane = pane(&mut ctx);
    let text = draw(&mut pane, (160, 40), &ctx).join("\n");
    for expected in [
        "Genre or mood   :  <Any>",
        "Heard before    :  <Half>",
        " jazz ",
        " folk ",
        "● heard  ● new",
        " Song 6 ",
        "Stop",
    ] {
        assert!(
            text.contains(expected),
            "{expected:?} is missing in\n{text}"
        );
    }
    // The queue has its own tab.
    assert!(!text.contains("Song 7"));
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
    let buffer = pane.form.fields().next().expect("a box").buffer;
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

    pane.toggle_region("folk", &ctx);
    assert_eq!(ctx.input.value(buffer), "jazz, folk");
    pane.toggle_region("jazz", &ctx);
    assert_eq!(ctx.input.value(buffer), "folk");
}

#[rstest]
fn names_on_the_map_can_be_clicked(mut ctx: Ctx, client_request_channel: Requests) {
    ctx.client_request_sender = client_request_channel.0.clone();
    let mut pane = pane(&mut ctx);
    let rows = draw(&mut pane, (160, 40), &ctx);
    let (y, x) = rows
        .iter()
        .enumerate()
        .find_map(|(y, row)| {
            let at = row.find(" jazz ")?;
            Some((y, row[..at].chars().count()))
        })
        .expect("a name on the map");
    let event = MouseEvent {
        x: x as u16 + 2,
        y: y as u16,
        kind: MouseEventKind::LeftClick,
    };
    pane.handle_mouse_event(event, &ctx).expect("click");
    assert_eq!(pane.session.inputs["sound"], "jazz");
}

#[test]
fn the_galaxy_turns_and_comes_to_rest() {
    let mut map = Map::new();
    map.load(stars());
    let session = session();
    let batch: Vec<_> = session.picks.iter().take(5).collect();
    let look = Look::new(&crate::config::theme::UiConfig::default());
    let area = Rect::new(0, 0, 80, 30);
    let start = Instant::now();
    let mut render = |view, after| {
        let mut buf = ratatui::buffer::Buffer::empty(area);
        let moving = map.render(
            area,
            &mut buf,
            &Scene {
                session: &session,
                batch: &batch,
                playing: Some(1),
                view,
                look: &look,
                now: start + Duration::from_millis(after),
            },
        );
        let bottom: String = (0..80).map(|x| buf[(x, 29)].symbol()).collect();
        (
            moving,
            bottom
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(render(View::Galaxy, 0), (false, vec![]));
    assert_eq!(render(View::Released, 0), (true, vec![]));
    assert!(render(View::Released, 400).0);
    let years = ["1960", "1980", "2000", "2010", "2024"];
    let (moving, scale) = render(View::Released, 1_000);
    assert!(!moving);
    assert_eq!(scale, years);
    render(View::Plays, 1_100);
    assert_eq!(
        render(View::Plays, 2_000).1,
        ["1K", "50K", "1M", "20M", "3B"]
    );
    // Nothing is known about listeners here, which is fine.
    render(View::Listeners, 2_100);
    render(View::Listened, 3_000);
    assert!(!render(View::Listened, 4_000).0);
    assert!(render(View::Closeup, 4_100).0);
    assert!(!render(View::Closeup, 5_000).0);
}
