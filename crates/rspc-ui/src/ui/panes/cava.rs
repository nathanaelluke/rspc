use std::{
    io::{Read, Write},
    path::PathBuf,
    process::{Child, Stdio},
    thread::JoinHandle,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use crossbeam::channel::{Receiver, RecvError, Sender, TryRecvError};
use crossterm::{
    cursor::{MoveTo, RestorePosition, SavePosition},
    queue,
    style::{PrintStyledContent, Stylize},
    terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate},
};
use ratatui::{
    Frame,
    layout::Rect,
    prelude::FromCrossterm,
    style::{Color, Style},
    widgets::Block,
};

use super::Pane;
use crate::{
    config::{
        cava::Cava,
        theme::cava::{CavaTheme, Orientation},
    },
    ctx::Ctx,
    mpd::commands::State,
    shared::{
        dependencies::CAVA,
        terminal::{TERMINAL, TtyWriter},
    },
    status_warn, try_skip,
    ui::{UiEvent, image::clear_area},
};

#[derive(Debug)]
pub struct CavaPane {
    area: Rect,
    handle: Option<JoinHandle<()>>,
    command_channel: (Sender<CavaCommand>, Receiver<CavaCommand>),
    is_modal_open: bool,
}

#[derive(Debug)]
enum CavaCommand {
    Start { area: Rect },
    Stop,
    Pause,
    ConfigChanged(Box<(Cava, CavaTheme)>),
}

struct ProcessGuard {
    handle: Child,
    config: PathBuf,
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.config);
        if let Err(e) = self.handle.kill() {
            log::error!("Failed to kill cava process: {e}");
            return;
        }
        if let Err(e) = self.handle.wait() {
            log::error!("Failed to wait for cava process to die: {e}");
        }
    }
}

/// The number of bars that fit and the width they take up together.
fn bar_layout(width: u16, bar_width: u16, bar_spacing: u16) -> Option<(u16, u16)> {
    let bars = width.checked_div(bar_width.checked_add(bar_spacing)?)?;
    let gaps = bars.checked_sub(1)?;
    Some((bars, bars * bar_width + gaps * bar_spacing))
}

/// How many rows one bar can fill.
fn bar_height(area: Rect, orientation: Orientation) -> u16 {
    match orientation {
        Orientation::Top | Orientation::Bottom => area.height,
        Orientation::Horizontal => area.height / 2,
    }
}

impl CavaPane {
    pub fn new() -> Self {
        Self {
            area: Rect::default(),
            handle: None,
            is_modal_open: false,
            command_channel: crossbeam::channel::bounded(0),
        }
    }

    /// Starts to draw if music plays and nothing covers the pane.
    fn run(&self, ctx: &Ctx) -> Result<()> {
        if self.is_modal_open || !matches!(ctx.status.state, State::Play) {
            return Ok(());
        }
        self.clear(ctx)?;
        self.command(CavaCommand::Start { area: self.area })
    }

    fn read_cava_data(
        height: u16,
        read_buffer: &mut [u8],
        columns: &mut [f32],
        stdout: &mut impl Read,
        stderr: &mut impl Read,
    ) -> Result<()> {
        if let Err(err) = stdout.read_exact(read_buffer) {
            let mut buf = String::new();
            stderr.read_to_string(&mut buf)?;
            log::error!(err:?, stderr = buf.as_str(); "Cava failed");
            bail!("Cava failed {err}");
        }

        for (column, bytes) in columns.iter_mut().zip(read_buffer.as_chunks().0) {
            let value = u16::from_le_bytes(*bytes);
            *column = f32::from(value) * f32::from(height) / f32::from(u16::MAX);
        }

        Ok(())
    }

    fn render_cava(
        writer: &TtyWriter,
        area: Rect,
        columns: &[f32],
        x_offset: u16,
        empty_bar_symbol: &str,
        theme: &CavaTheme,
    ) -> Result<()> {
        let mut writer = writer.lock();
        let height = bar_height(area, theme.orientation);

        queue!(writer, BeginSynchronizedUpdate, SavePosition)?;

        for (col_idx, column) in columns.iter().enumerate() {
            let x = area.x + x_offset + col_idx as u16 * (theme.bar_width + theme.bar_spacing);

            for level in 0..height {
                let color = theme.bar_color.get_color(usize::from(level), height);
                let fill_amount = (*column - f32::from(level)).clamp(0.0, 0.99);
                let mut draw = |y, symbols: &[String]| -> Result<()> {
                    let index = (fill_amount * symbols.len() as f32) as usize;
                    let symbol = match symbols.get(index) {
                        Some(symbol) if fill_amount >= 0.01 => {
                            symbol.as_str().with(color).on(theme.bg_color)
                        }
                        _ => empty_bar_symbol.on(theme.bg_color),
                    };
                    queue!(writer, MoveTo(x, y), PrintStyledContent(symbol))?;
                    Ok(())
                };

                let upward = area.y + height - 1 - level;
                let upright = &theme.bar_symbols;
                let inverted = &theme.inverted_bar_symbols;
                match theme.orientation {
                    Orientation::Bottom => draw(upward, upright)?,
                    Orientation::Top => draw(area.y + level, inverted)?,
                    Orientation::Horizontal => {
                        draw(upward, upright)?;
                        draw(area.y + height + level, inverted)?;
                    }
                }
            }
        }

        queue!(writer, RestorePosition, EndSynchronizedUpdate)?;
        writer.flush()?;

        Ok(())
    }

    fn spawn_cava(bars: u16, config: &Cava) -> Result<ProcessGuard> {
        // Other users must not be able to supply or redirect this file.
        let cfg_path = crate::shared::paths::create_runtime_dir()?
            .join(format!("cava-{}.conf", std::process::id()));
        std::fs::write(&cfg_path, config.to_cava_config_file(bars)?)?;

        match std::process::Command::new("cava")
            .arg("-p")
            .arg(&cfg_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .spawn()
        {
            Ok(handle) => Ok(ProcessGuard {
                handle,
                config: cfg_path,
            }),
            Err(err) => {
                let _ = std::fs::remove_file(&cfg_path);
                Err(err).context("Failed to start cava")
            }
        }
    }

    fn run_cava_loop(
        receiver: &Receiver<CavaCommand>,
        writer: &TtyWriter,
        mut cava_config: Cava,
        mut cava_theme: CavaTheme,
    ) -> Result<()> {
        let mut prev_command: Option<CavaCommand> = None;

        'outer: loop {
            log::trace!(prev_command:?; "Waiting for command");
            let command = prev_command.take().map_or_else(|| receiver.recv(), Ok);
            log::trace!(command:?; "Received command");
            let area = match command {
                Ok(CavaCommand::Start { area }) => area,
                Ok(CavaCommand::Pause) => {
                    continue 'outer;
                }
                Ok(CavaCommand::Stop) => {
                    break 'outer;
                }
                Ok(CavaCommand::ConfigChanged(new)) => {
                    log::trace!("Cava config changed, updating");
                    (cava_config, cava_theme) = *new;
                    continue 'outer;
                }
                // The pane is gone.
                Err(RecvError) => break 'outer,
            };
            let bar_width = cava_theme.bar_width;
            let bar_spacing = cava_theme.bar_spacing;
            let Some((bars, total_width)) = bar_layout(area.width, bar_width, bar_spacing) else {
                log::debug!(area:?; "No room for any cava bars");
                continue 'outer;
            };
            let empty_bar_symbol = " ".repeat(bar_width as usize);

            let x_offset = (area.width - total_width) / 2;

            let mut process = Self::spawn_cava(bars, &cava_config)?;
            let stdout = process
                .handle
                .stdout
                .as_mut()
                .context("Failed to spawn cava. No stdout.")?;
            let stderr = process
                .handle
                .stderr
                .as_mut()
                .context("Failed to spawn cava. No stderr.")?;

            let mut columns = vec![0_f32; bars as usize];
            let mut buf = vec![0_u8; 2 * bars as usize];

            let bar_height = bar_height(area, cava_theme.orientation);

            'inner: loop {
                Self::read_cava_data(bar_height, &mut buf, &mut columns, stdout, stderr)?;
                Self::render_cava(
                    writer,
                    area,
                    &columns,
                    x_offset,
                    &empty_bar_symbol,
                    &cava_theme,
                )?;

                match receiver.try_recv() {
                    Ok(CavaCommand::Stop) => {
                        break 'outer;
                    }
                    Ok(CavaCommand::Pause) => {
                        break 'inner;
                    }
                    Ok(command) => {
                        prev_command = Some(command);
                        break 'inner;
                    }
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => break 'outer,
                }
            }

            log::debug!("Cava finished outer loop iteration");
        }

        log::debug!("Cava thread finished");

        Ok(())
    }

    /// The thread also ends when cava does, for example because its audio source
    /// went away.
    fn is_running(&self) -> bool {
        (self.handle.as_ref()).is_some_and(|handle| !handle.is_finished())
    }

    fn spawn(&mut self, cava_config: Cava, cava_theme: CavaTheme) -> Result<()> {
        if self.is_running() {
            log::debug!("Cava already running, skipping spawn");
            return Ok(());
        }
        if !CAVA.installed {
            status_warn!(
                "Cava has not been found on your system. Please install it to use the visualiser."
            );
            return Ok(());
        }

        let writer = TERMINAL.writer();
        let receiver = self.command_channel.1.clone();

        self.handle = Some(
            std::thread::Builder::new()
                .name("cava".to_owned())
                .spawn(move || {
                    try_skip!(
                        Self::run_cava_loop(&receiver, &writer, cava_config, cava_theme),
                        "Cava thread encountered an error"
                    );
                })
                .context("Failed to spawn cava thread")?,
        );

        Ok(())
    }

    fn pause_and_clear(&self, ctx: &Ctx) -> Result<()> {
        log::debug!("Pausing cava and clearing its area");
        self.command(CavaCommand::Pause)?;
        // The area is clear already, and this would erase the popup.
        if self.is_modal_open {
            return Ok(());
        }
        self.clear(ctx)
    }

    fn clear(&self, ctx: &Ctx) -> Result<()> {
        let writer = TERMINAL.writer();
        let mut w = writer.lock();

        clear_area(w.by_ref(), ctx.config.theme.cava.bg_color.into(), self.area)?;

        Ok(())
    }

    fn command(&self, cmd: CavaCommand) -> Result<()> {
        if !self.is_running() {
            log::trace!(cmd:?; "Cava thread is not running, not sending command");
            return Ok(());
        }

        log::trace!(cmd:?; "Sending CavaCommand");
        self.command_channel
            .0
            .send_timeout(cmd, Duration::from_secs(3))
            .map_err(|err| anyhow!("Failed to send command to cava thread: {err}"))
    }
}

impl Pane for CavaPane {
    fn render(&mut self, frame: &mut Frame, area: Rect, ctx: &Ctx) -> anyhow::Result<()> {
        self.area = area;
        frame.render_widget(
            Block::default()
                .style(Style::default().bg(Color::from_crossterm(ctx.config.theme.cava.bg_color))),
            area,
        );

        Ok(())
    }

    fn calculate_areas(&mut self, area: Rect, _ctx: &Ctx) -> Result<()> {
        self.area = area;
        Ok(())
    }

    fn before_show(&mut self, ctx: &Ctx) -> Result<()> {
        self.spawn(ctx.config.cava.clone(), ctx.config.theme.cava.clone())?;
        self.run(ctx)
    }

    fn on_hide(&mut self, ctx: &Ctx) -> Result<()> {
        self.pause_and_clear(ctx)?;
        Ok(())
    }

    fn on_event(&mut self, event: &mut UiEvent, is_visible: bool, ctx: &Ctx) -> Result<()> {
        match event {
            UiEvent::Exit => {
                self.command(CavaCommand::Stop)?;
                if let Some(handle) = self.handle.take() {
                    handle.join().map_err(|_| anyhow!("Cava thread panicked"))?;
                }
            }
            UiEvent::ConfigChanged => {
                self.command(CavaCommand::ConfigChanged(Box::new((
                    ctx.config.cava.clone(),
                    ctx.config.theme.cava.clone(),
                ))))?;

                if is_visible {
                    self.run(ctx)?;
                }
            }
            UiEvent::Displayed if is_visible => self.run(ctx)?,
            UiEvent::Hidden if is_visible => self.pause_and_clear(ctx)?,
            // A popup stays open when the tab is changed, so hidden panes keep track too.
            UiEvent::ModalOpened => {
                if is_visible {
                    self.pause_and_clear(ctx)?;
                }
                self.is_modal_open = true;
            }
            UiEvent::ModalClosed => {
                self.is_modal_open = false;
                if is_visible {
                    self.run(ctx)?;
                }
            }
            UiEvent::PlaybackStateChanged if is_visible => match ctx.status.state {
                State::Play => self.run(ctx)?,
                State::Stop | State::Pause => self.pause_and_clear(ctx)?,
            },
            _ => {}
        }
        Ok(())
    }

    fn resize(&mut self, area: Rect, ctx: &Ctx) -> Result<()> {
        self.area = area;
        self.pause_and_clear(ctx)?;
        self.run(ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::fixtures::ctx;
    use rstest::rstest;

    #[rstest]
    fn closing_a_modal_while_paused_reenables_the_visualizer(mut ctx: Ctx) {
        let mut pane = CavaPane::new();
        pane.is_modal_open = true;
        ctx.status.state = State::Pause;
        let area = Rect::new(2, 3, 40, 5);
        pane.resize(area, &ctx).expect("resize while covered");
        pane.on_event(&mut UiEvent::ModalClosed, true, &ctx)
            .expect("close");
        assert!(!pane.is_modal_open);
        assert_eq!(pane.area, area);
    }

    #[rstest]
    fn nothing_starts_behind_a_popup(mut ctx: Ctx) {
        let mut pane = CavaPane::new();
        let commands = pane.command_channel.1.clone();
        let (seen, log) = crossbeam::channel::unbounded();
        pane.handle = Some(std::thread::spawn(move || {
            while let Ok(command) = commands.recv() {
                let stop = matches!(command, CavaCommand::Stop);
                seen.send(command).expect("log");
                if stop {
                    break;
                }
            }
        }));
        ctx.status.state = State::Play;
        // The popup opens on another tab.
        pane.on_event(&mut UiEvent::ModalOpened, false, &ctx)
            .expect("open");
        pane.before_show(&ctx).expect("show");
        ctx.status.state = State::Pause;
        pane.on_event(&mut UiEvent::PlaybackStateChanged, true, &ctx)
            .expect("pause");
        ctx.status.state = State::Play;
        pane.on_event(&mut UiEvent::PlaybackStateChanged, true, &ctx)
            .expect("play");
        pane.on_event(&mut UiEvent::ModalClosed, true, &ctx)
            .expect("close");
        pane.on_event(&mut UiEvent::Exit, true, &ctx).expect("exit");
        assert!(matches!(
            log.try_iter().collect::<Vec<_>>()[..],
            [
                CavaCommand::Pause,
                CavaCommand::Start { .. },
                CavaCommand::Stop
            ]
        ));
    }

    #[test]
    fn a_finished_thread_does_not_count_as_running() {
        let mut pane = CavaPane::new();
        assert!(!pane.is_running());
        let (stop, stopped) = crossbeam::channel::bounded::<()>(0);
        pane.handle = Some(std::thread::spawn(move || {
            assert!(stopped.recv().is_err());
        }));
        assert!(pane.is_running());
        drop(stop);
        while pane.handle.as_ref().is_some_and(|h| !h.is_finished()) {
            std::thread::yield_now();
        }
        assert!(!pane.is_running());
    }

    #[test]
    fn bars_are_only_laid_out_when_they_fit() {
        assert_eq!(bar_layout(10, 1, 1), Some((5, 9)));
        assert_eq!(bar_layout(2, 1, 1), Some((1, 1)));
        assert_eq!(bar_layout(1, 1, 1), None);
        assert_eq!(bar_layout(0, 1, 0), None);
        assert_eq!(bar_layout(10, 0, 0), None);
    }
}
