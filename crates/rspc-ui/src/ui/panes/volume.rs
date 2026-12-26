use anyhow::Result;
use ratatui::{Frame, prelude::Rect};

use super::Pane;
use crate::{
    config::tabs::VolumeType,
    ctx::Ctx,
    mpd::{
        commands::volume::Bound,
        mpd_client::{MpdClient, ValueChange},
    },
    shared::mouse_event::{MouseEvent, MouseEventKind},
};

#[derive(Debug)]
pub struct VolumePane {
    area: Rect,
    config: VolumeType,
}

impl VolumePane {
    pub fn new(config: VolumeType) -> Self {
        Self {
            area: Rect::default(),
            config,
        }
    }
}

impl Pane for VolumePane {
    fn render(&mut self, frame: &mut Frame, area: Rect, ctx: &Ctx) -> anyhow::Result<()> {
        self.area = area;

        match &self.config {
            VolumeType::Slider(config) => {
                if area.height < 1 || area.width < 1 {
                    return Ok(());
                }

                let symbols = &config.symbols;
                let filled_len = (f64::from(area.width - 1) * f64::from(*ctx.status.volume.value())
                    / 100.0) as u16;

                for i in 0..area.width {
                    let style = if i <= filled_len && filled_len > 0 {
                        config.filled_style
                    } else {
                        config.track_style
                    };

                    let (c, style) = if let Some(sym) = &config.symbols.start
                        && i == 0
                    {
                        (sym, style)
                    } else if i < filled_len {
                        (&symbols.filled, style)
                    } else if let Some(sym) = &config.symbols.end
                        && i == area.width - 1
                    {
                        (sym, style)
                    } else if i == filled_len {
                        (&symbols.thumb, config.thumb_style)
                    } else {
                        (&symbols.track, style)
                    };

                    frame.buffer_mut().set_string(area.x + i, area.y, c, style);
                }
            }
        }

        Ok(())
    }

    fn handle_mouse_event(&mut self, event: MouseEvent, ctx: &Ctx) -> Result<()> {
        let origin = match event.kind {
            MouseEventKind::Drag {
                drag_start_position,
            } => drag_start_position,
            _ => event.into(),
        };
        if !self.area.contains(origin) {
            return Ok(());
        }

        let step = ctx.config.volume_step.into();
        let change = match event.kind {
            MouseEventKind::LeftClick
            | MouseEventKind::DoubleClick
            | MouseEventKind::Drag { .. } => {
                let Some(volume) = slider_volume(self.area, event.x) else {
                    return Ok(());
                };
                ValueChange::Set(volume)
            }
            MouseEventKind::ScrollUp => ValueChange::Increase(step),
            MouseEventKind::ScrollDown => ValueChange::Decrease(step),
            _ => return Ok(()),
        };
        ctx.command(move |client| {
            client.volume(change)?;
            Ok(())
        });
        ctx.render()?;
        Ok(())
    }
}

fn slider_volume(area: Rect, x: u16) -> Option<u32> {
    let range = u32::from(area.width.saturating_sub(1));
    let offset = u32::from(x.saturating_sub(area.x)).min(range);
    (offset * 100 + range / 2).checked_div(range)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend, prelude::Rect};
    use rstest::rstest;

    use crate::{
        config::{
            tabs::VolumeType,
            theme::volume_slider::{Symbols, VolumeSliderConfig},
        },
        ctx::Ctx,
        mpd::commands::Volume,
        tests::fixtures::{ctx, terminal},
        ui::panes::{Pane, volume::VolumePane},
    };

    #[test]
    fn slider_clamps_drags_and_requires_distinct_endpoints() {
        let volume = |width, x| super::slider_volume(Rect::new(10, 0, width, 1), x);
        assert_eq!(volume(0, 10), None);
        assert_eq!(volume(1, 10), None);
        assert_eq!(volume(4, 0), Some(0));
        assert_eq!(volume(4, 11), Some(33));
        assert_eq!(volume(4, 12), Some(67));
        assert_eq!(volume(4, 13), Some(100));
        assert_eq!(volume(4, 20), Some(100));
    }

    fn pane() -> VolumePane {
        VolumePane::new(VolumeType::Slider(VolumeSliderConfig {
            symbols: Symbols {
                start: Some("♪".to_owned()),
                filled: "█".to_owned(),
                thumb: "●".to_owned(),
                track: "─".to_owned(),
                end: Some("♪".to_owned()),
            },
            ..Default::default()
        }))
    }

    #[rstest]
    fn volume_zero_is_correct(mut terminal: Terminal<TestBackend>, mut ctx: Ctx) {
        let mut pane = pane();
        ctx.status.volume = Volume::new(0);

        let buf = terminal
            .draw(|frame| {
                pane.render(frame, Rect::new(0, 0, 5, 1), &ctx).unwrap();
            })
            .unwrap()
            .buffer;

        assert_eq!(buf[(0, 0)].symbol(), "♪");
        assert_eq!(buf[(1, 0)].symbol(), "─");
        assert_eq!(buf[(2, 0)].symbol(), "─");
        assert_eq!(buf[(3, 0)].symbol(), "─");
        assert_eq!(buf[(4, 0)].symbol(), "♪");
    }

    #[rstest]
    fn volume_max_is_correct(mut terminal: Terminal<TestBackend>, mut ctx: Ctx) {
        let mut pane = pane();
        ctx.status.volume = Volume::new(100);

        let buf = terminal
            .draw(|frame| {
                pane.render(frame, Rect::new(0, 0, 5, 1), &ctx).unwrap();
            })
            .unwrap()
            .buffer;

        assert_eq!(buf[(0, 0)].symbol(), "♪");
        assert_eq!(buf[(1, 0)].symbol(), "█");
        assert_eq!(buf[(2, 0)].symbol(), "█");
        assert_eq!(buf[(3, 0)].symbol(), "█");
        assert_eq!(buf[(4, 0)].symbol(), "♪");
    }

    #[rstest]
    fn volume_half_is_correct(mut terminal: Terminal<TestBackend>, mut ctx: Ctx) {
        let mut pane = pane();
        ctx.status.volume = Volume::new(50);

        let buf = terminal
            .draw(|frame| {
                pane.render(frame, Rect::new(0, 0, 5, 1), &ctx).unwrap();
            })
            .unwrap()
            .buffer;

        assert_eq!(buf[(0, 0)].symbol(), "♪");
        assert_eq!(buf[(1, 0)].symbol(), "█");
        assert_eq!(buf[(2, 0)].symbol(), "●");
        assert_eq!(buf[(3, 0)].symbol(), "─");
        assert_eq!(buf[(4, 0)].symbol(), "♪");
    }
}
