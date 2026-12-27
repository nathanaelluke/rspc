use std::{collections::HashMap, time::Instant};

use anyhow::{Context, Result};
use itertools::Itertools;
use ratatui::{Frame, layout::Rect, style::Style, widgets::Block};

use super::{Pane as _, PaneContainer, Panes, panes::pane_call};
use crate::{
    config::{keys::CommonAction, tabs::SizedPaneOrSplit},
    ctx::Ctx,
    shared::{
        ext::{rect::RectExt, vec::VecExt},
        id::Id,
        keys::ActionEvent,
        mouse_event::{MouseEvent, MouseEventKind},
    },
    ui::input::InputResultEvent,
};

#[derive(Debug)]
pub struct PaneData {
    area: Rect,
    block_area: Rect,
    focusable: bool,
    active: Instant,
}

impl PaneData {
    fn new(focusable: bool) -> Self {
        Self {
            focusable,
            active: Instant::now(),
            area: Rect::default(),
            block_area: Rect::default(),
        }
    }
}

#[derive(Debug)]
pub struct TabScreen {
    focused: Id,
    pub panes: SizedPaneOrSplit,
    pane_data: HashMap<Id, PaneData>,
    initialized: bool,
}

impl TabScreen {
    pub fn new(panes: SizedPaneOrSplit) -> Result<Self> {
        let focused = panes
            .panes_iter()
            .next()
            .context("Tab needs at least one pane to be valid!")?
            .id;
        Ok(Self {
            panes,
            focused,
            initialized: false,
            pane_data: HashMap::default(),
        })
    }

    fn set_focused(&mut self, id: Id) {
        self.focused = id;
        if let Some(data) = self.pane_data.get_mut(&id) {
            data.active = Instant::now();
        }
    }
}

impl TabScreen {
    pub fn render(
        &mut self,
        pane_container: &mut PaneContainer,
        frame: &mut Frame,
        area: Rect,
        ctx: &Ctx,
    ) -> Result<()> {
        let focused = self.panes.panes_iter().find(|pane| pane.id == self.focused);
        self.panes.for_each_pane_custom_data(
            area,
            frame,
            &mut |pane, area, block, block_area, bg_color, frame| {
                let pane_data = self
                    .pane_data
                    .entry(pane.id)
                    .or_insert_with(|| PaneData::new(pane.is_focusable()));
                pane_data.area = area;
                pane_data.block_area = block_area;
                let block = block.border_style(if focused.is_some_and(|p| p.id == pane.id) {
                    pane.border_active_style
                        .unwrap_or_else(|| ctx.config.as_focused_border_style())
                } else {
                    pane.border_style
                        .unwrap_or_else(|| ctx.config.as_border_style())
                });
                if let Some(bg_color) = bg_color {
                    frame
                        .render_widget(Block::default().style(Style::default().bg(bg_color)), area);
                }

                let mut pane_instance = pane_container.get_mut(&pane.pane, ctx)?;
                pane_call!(pane_instance, render(frame, area, ctx))?;
                frame.render_widget(block, block_area);
                Ok(())
            },
            &mut |block, block_area, background_color, frame| {
                if let Some(bg_color) = background_color {
                    frame.render_widget(
                        Block::default().style(Style::default().bg(bg_color)),
                        block.inner(block_area),
                    );
                }
                frame.render_widget(block, block_area);
                Ok(())
            },
            ctx,
        )?;
        Ok(())
    }

    pub(in crate::ui) fn handle_insert_mode(
        &mut self,
        panes: &mut PaneContainer,
        kind: InputResultEvent,
        ctx: &mut Ctx,
    ) -> Result<()> {
        let Some(focused) = self.panes.panes_iter().find(|pane| pane.id == self.focused) else {
            log::error!(
                "Unable to find focused pane, this should not happen. Please report this issue."
            );
            return Ok(());
        };

        let mut pane = panes.get_mut(&focused.pane, ctx)?;
        pane_call!(pane, handle_insert_mode(kind, ctx))?;

        Ok(())
    }

    pub(in crate::ui) fn handle_action(
        &mut self,
        panes: &mut PaneContainer,
        event: &mut ActionEvent,
        ctx: &mut Ctx,
    ) -> Result<()> {
        let Some(focused_pane_data) = self.pane_data.get(&self.focused) else {
            log::warn!(focused:? = self.focused, pane_areas:? = self.pane_data; "Tried to find focused pane area but it does not exist");
            return Ok(());
        };
        let focused_area = focused_pane_data.area;

        let Some(
            action @ (CommonAction::PaneUp
            | CommonAction::PaneDown
            | CommonAction::PaneRight
            | CommonAction::PaneLeft),
        ) = event.claim_common()
        else {
            event.abandon();
            let Some(focused) = self.panes.panes_iter().find(|pane| pane.id == self.focused) else {
                log::error!(
                    "Unable to find focused pane, this should not happen. Please report this issue."
                );
                return Ok(());
            };
            let mut pane = panes.get_mut(&focused.pane, ctx)?;
            return pane_call!(pane, handle_action(event, ctx));
        };

        let candidates = match action {
            CommonAction::PaneUp => self
                .panes_directly_above(focused_area)
                .collect_vec()
                .or_else_if_empty(|| self.closest_panes_above(focused_area)),
            CommonAction::PaneDown => self
                .panes_directly_below(focused_area)
                .collect_vec()
                .or_else_if_empty(|| self.closest_panes_below(focused_area)),
            CommonAction::PaneRight => self
                .panes_directly_right(focused_area)
                .collect_vec()
                .or_else_if_empty(|| self.closest_panes_right(focused_area)),
            _ => self
                .panes_directly_left(focused_area)
                .collect_vec()
                .or_else_if_empty(|| self.closest_panes_left(focused_area)),
        };
        let most_recent = candidates
            .into_iter()
            .max_by_key(|(_, data)| data.active)
            .map(|(id, _)| *id);

        if let Some(id) = most_recent {
            self.set_focused(id);
        }
        ctx.render()?;

        Ok(())
    }

    pub(in crate::ui) fn handle_mouse_event(
        &mut self,
        panes: &mut PaneContainer,
        event: MouseEvent,
        ctx: &Ctx,
    ) -> Result<()> {
        let pane_id = {
            let Some((pane_id, data)) = self
                .pane_data
                .iter()
                .find(|(_, PaneData { area, .. })| area.contains(event.into()))
            else {
                return Ok(());
            };

            let id = *pane_id;

            if matches!(event.kind, MouseEventKind::LeftClick) && data.focusable {
                self.set_focused(id);
            }

            id
        };

        let Some(pane) = self.panes.panes_iter().find(|pane| pane.id == pane_id) else {
            return Ok(());
        };

        let mut pane = panes.get_mut(&pane.pane, ctx)?;
        pane_call!(pane, handle_mouse_event(event, ctx))?;

        Ok(())
    }

    pub fn on_hide(&mut self, panes: &mut PaneContainer, ctx: &Ctx) -> Result<()> {
        for pane in self.panes.panes_iter() {
            let mut pane = panes.get_mut(&pane.pane, ctx)?;
            pane_call!(pane, on_hide(ctx))?;
        }
        Ok(())
    }

    pub fn before_show(
        &mut self,
        pane_container: &mut PaneContainer,
        area: Rect,
        ctx: &Ctx,
    ) -> Result<()> {
        self.panes.for_each_pane(
            area,
            &mut |pane, pane_area, _, block_area, _| {
                let pane_data = self
                    .pane_data
                    .entry(pane.id)
                    .or_insert_with(|| PaneData::new(pane.is_focusable()));
                pane_data.area = pane_area;
                pane_data.block_area = block_area;
                let mut pane_instance = pane_container.get_mut(&pane.pane, ctx)?;
                pane_call!(pane_instance, calculate_areas(pane_area, ctx))?;
                pane_call!(pane_instance, before_show(ctx))?;
                Ok(())
            },
            ctx,
        )?;
        if !self.initialized {
            let pane_to_focus = self
                .pane_data
                .iter()
                .filter(|(_, PaneData { focusable, .. })| *focusable)
                .min_by(
                    |(_, PaneData { area: a, .. }), (_, PaneData { area: b, .. })| {
                        a.left().cmp(&b.left()).then(a.top().cmp(&b.top()))
                    },
                )
                .and_then(|entry| self.panes.panes_iter().find(|pane| &pane.id == entry.0))
                .map(|pane| pane.id);

            if let Some(pane) = pane_to_focus {
                self.set_focused(pane);
            }
            self.initialized = true;
        }

        Ok(())
    }

    pub fn resize(
        &mut self,
        pane_container: &mut PaneContainer,
        area: Rect,
        ctx: &Ctx,
    ) -> Result<()> {
        self.panes.for_each_pane(
            area,
            &mut |pane, pane_area, _, block_area, _| {
                let pane_data = self
                    .pane_data
                    .entry(pane.id)
                    .or_insert_with(|| PaneData::new(pane.is_focusable()));
                pane_data.area = pane_area;
                pane_data.block_area = block_area;
                let mut pane_instance = pane_container.get_mut(&pane.pane, ctx)?;
                pane_call!(pane_instance, calculate_areas(pane_area, ctx))?;
                pane_call!(pane_instance, resize(pane_area, ctx))?;
                Ok(())
            },
            ctx,
        )
    }

    fn panes_directly_above(&self, focused_area: Rect) -> impl Iterator<Item = (&Id, &PaneData)> {
        self.pane_data.iter().filter(move |data| {
            data.1.focusable
                && focused_area.top() == data.1.block_area.bottom()
                && data.1.block_area.overlaps_in_x(&focused_area)
        })
    }

    fn closest_panes_above(&self, focused_area: Rect) -> Vec<(&Id, &PaneData)> {
        self.pane_data
            .iter()
            .filter(|data| {
                data.1.focusable
                    && focused_area.top() > data.1.block_area.bottom()
                    && data.1.block_area.overlaps_in_x(&focused_area)
            })
            .max_set_by(|a, b| a.1.area.bottom().cmp(&b.1.area.bottom()))
    }

    fn panes_directly_below(&self, focused_area: Rect) -> impl Iterator<Item = (&Id, &PaneData)> {
        self.pane_data.iter().filter(move |data| {
            data.1.focusable
                && focused_area.bottom() == data.1.block_area.top()
                && data.1.block_area.overlaps_in_x(&focused_area)
        })
    }

    fn closest_panes_below(&self, focused_area: Rect) -> Vec<(&Id, &PaneData)> {
        self.pane_data
            .iter()
            .filter(|data| {
                data.1.focusable
                    && focused_area.bottom() < data.1.block_area.top()
                    && data.1.block_area.overlaps_in_x(&focused_area)
            })
            .min_set_by(|a, b| a.1.area.top().cmp(&b.1.area.top()))
    }

    fn panes_directly_left(&self, focused_area: Rect) -> impl Iterator<Item = (&Id, &PaneData)> {
        self.pane_data.iter().filter(move |data| {
            data.1.focusable
                && focused_area.left() == data.1.block_area.right()
                && data.1.block_area.overlaps_in_y(&focused_area)
        })
    }

    fn closest_panes_left(&self, focused_area: Rect) -> Vec<(&Id, &PaneData)> {
        self.pane_data
            .iter()
            .filter(|data| {
                data.1.focusable
                    && focused_area.left() > data.1.block_area.right()
                    && data.1.block_area.overlaps_in_y(&focused_area)
            })
            .max_set_by(|a, b| a.1.area.right().cmp(&b.1.area.right()))
    }

    fn panes_directly_right(&self, focused_area: Rect) -> impl Iterator<Item = (&Id, &PaneData)> {
        self.pane_data.iter().filter(move |data| {
            data.1.focusable
                && focused_area.right() == data.1.block_area.left()
                && data.1.block_area.overlaps_in_y(&focused_area)
        })
    }

    fn closest_panes_right(&self, focused_area: Rect) -> Vec<(&Id, &PaneData)> {
        self.pane_data
            .iter()
            .filter(|data| {
                data.1.focusable
                    && focused_area.right() < data.1.block_area.left()
                    && data.1.block_area.overlaps_in_y(&focused_area)
            })
            .min_set_by(|a, b| a.1.area.left().cmp(&b.1.area.left()))
    }
}

#[cfg(test)]
mod tests {
    use crossbeam::channel::{Receiver, Sender};
    use rstest::rstest;

    use super::*;
    use crate::{
        AppEvent,
        shared::events::{ClientRequest, WorkRequest},
        tests::fixtures::{app_event_channel, client_request_channel, ctx, work_request_channel},
    };

    #[rstest]
    fn resizing_keeps_each_pane_its_own_area(
        mut ctx: Ctx,
        app_event_channel: (Sender<AppEvent>, Receiver<AppEvent>),
        client_request_channel: (Sender<ClientRequest>, Receiver<ClientRequest>),
        work_request_channel: (Sender<WorkRequest>, Receiver<WorkRequest>),
    ) {
        ctx.work_sender = work_request_channel.0.clone();
        ctx.app_event_sender = app_event_channel.0.clone();
        ctx.client_request_sender = client_request_channel.0.clone();
        let tab = ctx
            .config
            .tabs
            .tabs
            .values()
            .find(|tab| tab.panes.panes_iter().count() > 1)
            .expect("a default tab with several panes");
        let mut screen = TabScreen::new(tab.panes.clone()).expect("tab screen");
        let mut panes = PaneContainer::new(&ctx).expect("panes");
        let area = Rect::new(0, 0, 100, 40);

        screen
            .before_show(&mut panes, area, &ctx)
            .expect("show the tab");
        let areas = |screen: &TabScreen| {
            let mut areas = screen
                .pane_data
                .iter()
                .map(|(id, data)| (*id, data.area))
                .collect_vec();
            areas.sort_by_key(|(_, area)| (area.x, area.y, area.width, area.height));
            areas
        };
        let before = areas(&screen);
        screen.resize(&mut panes, area, &ctx).expect("resize");

        assert_eq!(areas(&screen), before);
    }

    #[rstest]
    fn the_closest_pane_on_the_left_is_judged_by_its_near_edge(ctx: Ctx) {
        let tab = ctx.config.tabs.tabs.values().next().expect("a default tab");
        let mut screen = TabScreen::new(tab.panes.clone()).expect("tab screen");
        let mut add = |area| {
            let id = crate::shared::id::new();
            let data = PaneData {
                area,
                block_area: area,
                ..PaneData::new(true)
            };
            screen.pane_data.insert(id, data);
            id
        };
        // The wide pane starts further left but ends nearer than the narrow one.
        let wide = add(Rect::new(0, 0, 18, 10));
        add(Rect::new(2, 0, 5, 10));

        let closest = screen.closest_panes_left(Rect::new(20, 0, 5, 10));
        assert_eq!(closest.iter().map(|(id, _)| **id).collect_vec(), [wide]);
    }
}
