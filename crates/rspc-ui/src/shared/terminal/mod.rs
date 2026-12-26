use std::sync::LazyLock;

use anyhow::Result;
use crossterm::{
    cursor::Show,
    event::{
        DisableMouseCapture, EnableMouseCapture, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};

use crate::{
    config::album_art::{ImageMethod, ImageMethodFile},
    shared::{env::ENV, terminal::crossterm_backend::CrosstermLockingBackend, tmux::IS_TMUX},
};

mod crossterm_backend;
mod emulator;
mod features;
mod tty;

pub use emulator::Emulator;
pub use features::ImageBackend;
pub use tty::TtyWriter;

#[must_use]
pub struct TerminalGuard {
    mouse: bool,
    keyboard: bool,
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return; // The panic hook already restored the terminal.
        }
        Terminal::restore(self.mouse, self.keyboard);
    }
}

pub struct Terminal {
    writer: TtyWriter,
    emulator: Emulator,
    kitty_keyboard_protocol: bool,
    kitty_graphics: LazyLock<bool>,
    sixel: LazyLock<bool>,
    ueberzug_x11: LazyLock<bool>,
    ueberzug_wayland: LazyLock<bool>,
    zellij: bool,
}

pub static TERMINAL: LazyLock<Terminal> = LazyLock::new(Terminal::init);

impl Terminal {
    pub fn init() -> Self {
        let zellij = ENV.var("ZELLIJ").is_ok_and(|v| !v.is_empty());
        let kitty_keyboard_protocol = features::detect_kitty_keyboard()
            .inspect_err(
                |err| log::error!(err:?; "Failed to determine kitty keyboard protocol support"),
            )
            .unwrap_or_default();
        let emulator = Emulator::detect()
            .inspect_err(|err| log::error!(err:?; "Failed to detect terminal emulator"))
            .unwrap_or_default();
        let sixel: LazyLock<_> = LazyLock::new(|| {
            features::detect_sixel()
                .inspect_err(|err| log::error!(err:?; "Failed to determine sixel support"))
                .unwrap_or_default()
        });
        let kitty_graphics: LazyLock<_> = LazyLock::new(|| {
            features::detect_kitty_graphics()
                .inspect_err(|err| log::error!(err:?; "Failed to determine kitty graphics support"))
                .unwrap_or_default()
        });

        let ueberzug_x11: LazyLock<bool> = LazyLock::new(features::detect_ueberzug_x11);
        let ueberzug_wayland: LazyLock<bool> = LazyLock::new(features::detect_ueberzug_wayland);

        Terminal {
            writer: TtyWriter::new(),
            emulator,
            kitty_keyboard_protocol,
            kitty_graphics,
            sixel,
            ueberzug_x11,
            ueberzug_wayland,
            zellij,
        }
    }

    pub fn writer(&self) -> TtyWriter {
        self.writer.clone()
    }

    pub fn emulator(&self) -> Emulator {
        self.emulator
    }

    pub fn ueberzug_x11(&self) -> bool {
        *self.ueberzug_x11
    }

    pub fn ueberzug_wayland(&self) -> bool {
        *self.ueberzug_wayland
    }

    pub fn keyboard_protocol_kitty(&self) -> bool {
        self.kitty_keyboard_protocol
    }

    pub fn zellij(&self) -> bool {
        self.zellij
    }

    pub fn resolve_image_backend(&self, requested_backend: ImageMethodFile) -> ImageMethod {
        let result = match requested_backend {
            ImageMethodFile::UeberzugWayland if self.ueberzug_wayland() => {
                ImageMethod::UeberzugWayland
            }
            ImageMethodFile::UeberzugWayland => {
                log::warn!("UeberzugWayland requested but not supported, falling back to Block");
                ImageMethod::Block
            }
            ImageMethodFile::UeberzugX11 if self.ueberzug_x11() => ImageMethod::UeberzugX11,
            ImageMethodFile::UeberzugX11 => {
                log::warn!("UeberzugX11 requested but not supported, falling back to Block");
                ImageMethod::Block
            }
            ImageMethodFile::Iterm2 => ImageMethod::Iterm2,
            ImageMethodFile::Kitty => ImageMethod::Kitty,
            ImageMethodFile::Sixel => ImageMethod::Sixel,
            ImageMethodFile::Block => ImageMethod::Block,
            ImageMethodFile::None => ImageMethod::None,
            ImageMethodFile::Auto if self.zellij => {
                log::debug!(requested_backend:?; "Zellij detected, disabling image backend");
                ImageMethod::None
            }
            ImageMethodFile::Auto => self.autodetect_image_backend().into(),
        };

        log::debug!(requested_backend:?, resolved_backend:? = result, tmux = *IS_TMUX; "Resolved image backend");

        result
    }

    pub fn autodetect_image_backend(&self) -> ImageBackend {
        use ImageBackend as B;

        let mut all_backends = vec![B::Kitty, B::Iterm2, B::Sixel];

        match self.emulator {
            // Konsole supports kitty but its implementation is incomplete and cannot work with
            // rspc because the unicode placeholders support is missing.
            // Sixel and Iterm2 are also supported by Konsole but they have other issues like the
            // screen not clearing up properly.
            // This means that we cannot reliably support any of the preferred image backends and
            // have to rely on the fallback ones.
            Emulator::Konsole => all_backends.clear(),
            // These mostly support just Iterm2. Since Iterm2 does not have (to my knowledge) a
            // proper way to reliably test for support we have to explicitly list terminals that are
            // supposed to use Iterm2.
            Emulator::WezTerm => all_backends.retain(|b| matches!(b, B::Iterm2 | B::Sixel)),
            Emulator::VSCode => all_backends.retain(|b| matches!(b, B::Iterm2)),
            Emulator::Tabby => all_backends.retain(|b| matches!(b, B::Iterm2)),
            Emulator::Iterm2 => all_backends.retain(|b| matches!(b, B::Iterm2)),
            // All other terminals use full feature detection so Iterm2 should be removed from
            // tested backends.
            _ => all_backends.retain(|b| !matches!(b, B::Iterm2)),
        }

        // Ueberzugpp should be tested for all terminals except Konsole(size and
        // position issues) if no other backend was found before it.
        if !matches!(self.emulator, Emulator::Konsole) {
            all_backends.push(B::UeberzugWayland);
            all_backends.push(B::UeberzugX11);
        }

        for backend in all_backends {
            if self.is_backend_supported(backend) {
                return backend;
            }
        }

        // Use Block as a fallback as that should work pretty much anywhere
        return ImageBackend::Block;
    }

    fn is_backend_supported(&self, backend: ImageBackend) -> bool {
        match backend {
            ImageBackend::Kitty => *self.kitty_graphics,
            // Iterm2 does not have feature detection, assume it is supported if it is asked for.
            ImageBackend::Iterm2 => true,
            ImageBackend::Sixel => *self.sixel,
            ImageBackend::UeberzugWayland => *self.ueberzug_wayland,
            ImageBackend::UeberzugX11 => *self.ueberzug_x11,
            // Block should be supported everywhere.
            ImageBackend::Block => true,
        }
    }

    fn restore(mouse: bool, keyboard: bool) {
        // Restore input even when stdout is no longer writable.
        if let Err(err) = disable_raw_mode() {
            eprintln!("Failed to disable terminal raw mode: {err}");
        }
        let mut writer = std::io::stdout();
        if mouse {
            let _ = execute!(writer, DisableMouseCapture);
        }
        if keyboard {
            let _ = execute!(writer, PopKeyboardEnhancementFlags);
        }
        if let Err(err) = execute!(writer, LeaveAlternateScreen, Show) {
            eprintln!("Failed to leave alternate screen: {err}");
        }
    }

    pub fn setup(
        enable_mouse: bool,
    ) -> Result<(TerminalGuard, ratatui::Terminal<CrosstermLockingBackend>)> {
        let keyboard = TERMINAL.kitty_keyboard_protocol;
        let original_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            Self::restore(enable_mouse, keyboard);
            original_hook(info);
        }));

        enable_raw_mode()?;
        let mut guard = TerminalGuard {
            mouse: false,
            keyboard: false,
        };
        let mut writer = TERMINAL.writer();
        execute!(writer, EnterAlternateScreen)?;
        if enable_mouse {
            execute!(writer, EnableMouseCapture)?;
            guard.mouse = true;
        }

        if keyboard {
            execute!(
                writer,
                PushKeyboardEnhancementFlags(
                    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS,
                )
            )?;
            guard.keyboard = true;
        }
        let mut terminal = ratatui::Terminal::new(CrosstermLockingBackend::new(writer))?;
        terminal.clear()?;
        Ok((guard, terminal))
    }
}
