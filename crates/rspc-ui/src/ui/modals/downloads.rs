use std::path::PathBuf;

use anyhow::Result;
use ratatui::{
    Frame,
    layout::{Constraint, Margin, Rect},
    macros::{constraint, constraints},
    style::Style,
    symbols::border,
    widgets::{Block, Borders, Cell, Clear, Row, Table, TableState},
};

use crate::{
    config::keys::CommonAction,
    ctx::Ctx,
    shared::{
        ext::rect::RectExt,
        id::{self, Id},
        keys::ActionEvent,
        mouse_event::{MouseEvent, MouseEventKind},
        mpd_client_ext::{MpdClientExt, QueuePlace},
        ytdlp::{DownloadId, DownloadState},
    },
    ui::{
        UiEvent,
        dirstack::DirState,
        modal,
        modals::{Modal, info_modal::InfoModal, menu::modal::MenuModal},
    },
};

#[derive(Debug)]
pub struct DownloadsModal {
    id: Id,
    ids: Vec<DownloadId>,
    state: DirState<TableState>,
    table_area: Rect,
}

impl Modal for DownloadsModal {
    fn id(&self) -> Id {
        self.id
    }

    fn render(&mut self, frame: &mut Frame, ctx: &mut Ctx) -> Result<()> {
        let height = ctx.ytdlp_manager.len().saturating_add(3).clamp(4, 20) as u16;
        let popup_area = frame
            .area()
            .centered(constraint!(==90), Constraint::Length(height));
        frame.render_widget(Clear, popup_area);
        if let Some(bg_color) = ctx.config.theme.modal_background_color {
            frame.render_widget(
                Block::default().style(Style::default().bg(bg_color)),
                popup_area,
            );
        }

        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(border::PLAIN)
            .border_style(ctx.config.as_border_style())
            .title_alignment(ratatui::prelude::Alignment::Center)
            .title("Downloads");

        let table_area = block.inner(popup_area).inner(Margin {
            horizontal: 1,
            vertical: 0,
        });

        let mut rows = ctx.ytdlp_manager.map_values(|item| {
            Row::new([
                Cell::from(""), // marker
                Cell::from(item.inner.id.clone()),
                Cell::from(item.inner.kind.to_string()),
                Cell::from(item.state.to_string()).style(item.state.as_style(ctx)),
            ])
        });
        let item_count = rows.len();
        if rows.is_empty() {
            rows.push(Row::new(["", "No downloads", "", ""]));
        }
        let table = Table::new(rows, constraints![==1, ==33%, ==33%, ==34%])
            .column_spacing(2)
            .row_highlight_style(ctx.config.theme.current_item_style)
            .header(Row::new(["", "Id", "Source", "State"]));

        self.state.set_content_and_viewport_len(
            ctx.ytdlp_manager.len(),
            table_area.height.saturating_sub(1) as usize,
        );
        frame.render_stateful_widget(table, table_area, self.state.as_render_state_ref());
        frame.render_widget(block, popup_area);
        if let Some(scrollbar) = ctx.config.as_styled_scrollbar()
            && item_count > table_area.height.saturating_sub(1) as usize
        {
            frame.render_stateful_widget(
                scrollbar,
                popup_area.inner(Margin {
                    horizontal: 0,
                    vertical: 1,
                }),
                self.state.as_scrollbar_state_ref(),
            );
        }

        self.table_area = table_area.shrink_from_top(1); // Subtract header height

        Ok(())
    }

    fn handle_key(&mut self, key: &mut ActionEvent, ctx: &mut Ctx) -> Result<()> {
        if let Some(action) = key.claim_common() {
            match action {
                CommonAction::Down => {
                    self.state
                        .next(ctx.config.scrolloff, ctx.config.wrap_navigation);
                    ctx.render()?;
                }
                CommonAction::Up => {
                    self.state
                        .prev(ctx.config.scrolloff, ctx.config.wrap_navigation);
                    ctx.render()?;
                }
                CommonAction::Close => {
                    self.hide(ctx)?;
                }
                CommonAction::Confirm => {
                    self.create_menu(ctx);
                }
                CommonAction::DownHalf => {
                    self.state.next_half_viewport(ctx.config.scrolloff);
                    ctx.render()?;
                }
                CommonAction::UpHalf => {
                    self.state.prev_half_viewport(ctx.config.scrolloff);
                    ctx.render()?;
                }
                CommonAction::PageUp => {
                    self.state.prev_viewport(ctx.config.scrolloff);
                    ctx.render()?;
                }
                CommonAction::PageDown => {
                    self.state.next_viewport(ctx.config.scrolloff);
                    ctx.render()?;
                }
                CommonAction::Top => {
                    self.state.first();
                    ctx.render()?;
                }
                CommonAction::Bottom => {
                    self.state.last();
                    ctx.render()?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn handle_mouse_event(&mut self, event: MouseEvent, ctx: &mut Ctx) -> Result<()> {
        if !self.table_area.contains(event.into()) {
            return Ok(());
        }

        let clicked_row: usize = event.y.saturating_sub(self.table_area.y).into();
        let Some(idx) = self.state.get_at_rendered_row(clicked_row) else {
            return Ok(());
        };

        match event.kind {
            MouseEventKind::LeftClick => {
                self.state.select(Some(idx), ctx.config.scrolloff);
                ctx.render()?;
            }
            MouseEventKind::DoubleClick
            | MouseEventKind::MiddleClick
            | MouseEventKind::RightClick => {
                self.state.select(Some(idx), ctx.config.scrolloff);
                self.create_menu(ctx);
                ctx.render()?;
            }
            MouseEventKind::ScrollDown => {
                self.state
                    .scroll_down(ctx.config.scroll_amount, ctx.config.scrolloff);
                ctx.render()?;
            }
            MouseEventKind::ScrollUp => {
                self.state
                    .scroll_up(ctx.config.scroll_amount, ctx.config.scrolloff);
                ctx.render()?;
            }
            MouseEventKind::Drag {
                drag_start_position: _,
            } => {}
        }
        Ok(())
    }

    fn on_event(&mut self, event: &mut UiEvent, ctx: &Ctx) -> Result<()> {
        match event {
            UiEvent::DownloadsUpdated => {
                self.ids = ctx.ytdlp_manager.ids();
                self.state.set_content_len(Some(self.ids.len()));
                if self.state.get_selected().is_none() {
                    self.state.first();
                }
                ctx.render()?;
            }
            _ => {}
        }
        Ok(())
    }
}

impl DownloadsModal {
    pub fn new(ctx: &Ctx) -> Self {
        let ids = ctx.ytdlp_manager.ids();
        let mut state = DirState::default();
        state.set_content_len(Some(ids.len()));
        state.first();

        Self {
            id: id::new(),
            ids,
            state,
            table_area: Rect::default(),
        }
    }

    fn create_menu(&self, ctx: &Ctx) {
        let Some(id) = self
            .state
            .get_selected()
            .and_then(|idx| self.ids.get(idx).copied())
        else {
            return;
        };
        let Some(download) = ctx.ytdlp_manager.get(id) else {
            return;
        };

        let actions = match &download.state {
            DownloadState::Queued => vec![ContextAction::Cancel],
            DownloadState::Downloading => return,
            DownloadState::Completed { logs, path } => vec![
                ContextAction::Add(path.clone()),
                ContextAction::Logs(logs.clone()),
            ],
            DownloadState::Failed { logs } => {
                vec![ContextAction::Retry, ContextAction::Logs(logs.clone())]
            }
            DownloadState::Canceled => vec![ContextAction::Requeue],
            DownloadState::AlreadyDownloaded { path } => vec![ContextAction::Add(path.clone())],
        };

        let modal = MenuModal::new(ctx)
            .list_section(ctx, |mut section| {
                for action in actions {
                    section.add_item(action.to_string(), move |ctx| {
                        action.run(id, ctx);
                        Ok(())
                    });
                }
                Some(section)
            })
            .list_section(ctx, |section| Some(section.item("Cancel", |_ctx| Ok(()))))
            .build();
        modal!(ctx, modal);
    }
}

#[derive(strum::Display)]
enum ContextAction {
    #[strum(to_string = "Cancel download")]
    Cancel,
    #[strum(to_string = "Add to queue")]
    Add(PathBuf),
    #[strum(to_string = "Download")]
    Requeue,
    #[strum(to_string = "Show logs")]
    Logs(Vec<String>),
    #[strum(to_string = "Retry")]
    Retry,
}

impl ContextAction {
    fn run(self, id: DownloadId, ctx: &Ctx) {
        match self {
            Self::Cancel => ctx.ytdlp_manager.cancel_download(id),
            Self::Requeue | Self::Retry => ctx.ytdlp_manager.redownload(id),
            Self::Add(path) => {
                let cache_dir = ctx.config.cache_dir.clone();
                ctx.command(move |client| {
                    client.add_downloaded_file_to_queue(
                        path,
                        cache_dir.as_deref(),
                        &QueuePlace::default(),
                    )?;
                    Ok(())
                });
            }
            Self::Logs(logs) => {
                let modal = InfoModal::builder()
                    .ctx(ctx)
                    .title("Logs")
                    .percent_width(80)
                    .message(logs)
                    .replacement_id("download_logs")
                    .build();
                modal!(ctx, modal);
            }
        }
    }
}

impl DownloadState {
    fn as_style(&self, ctx: &Ctx) -> Style {
        match self {
            DownloadState::Queued => ctx.config.theme.level_styles.info,
            DownloadState::Downloading => ctx.config.theme.level_styles.warn,
            DownloadState::Completed { .. } => ctx.config.theme.level_styles.info,
            DownloadState::AlreadyDownloaded { .. } => ctx.config.theme.level_styles.info,
            DownloadState::Failed { .. } => ctx.config.theme.level_styles.error,
            DownloadState::Canceled => ctx.config.theme.level_styles.error,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rstest::rstest;

    use super::*;
    use crate::tests::fixtures::ctx;

    #[rstest]
    fn wheel_and_half_page_keys_move_the_right_way(mut ctx: Ctx) {
        let mut modal = DownloadsModal::new(&ctx);
        modal.table_area = Rect::new(0, 0, 10, 10);
        modal.state.set_content_and_viewport_len(100, 10);
        modal.state.select(Some(50), 0);
        let offset = modal.state.offset();

        let wheel = |kind| MouseEvent { x: 1, y: 1, kind };
        modal
            .handle_mouse_event(wheel(MouseEventKind::ScrollDown), &mut ctx)
            .expect("scroll down");
        assert!(modal.state.offset() > offset);
        modal
            .handle_mouse_event(wheel(MouseEventKind::ScrollUp), &mut ctx)
            .expect("scroll up");
        assert_eq!(modal.state.offset(), offset);

        modal.state.select(Some(50), 0);
        let mut key = ActionEvent::from(Arc::new(vec![CommonAction::UpHalf.into()]));
        modal.handle_key(&mut key, &mut ctx).expect("half page up");
        assert_eq!(modal.state.get_selected(), Some(45));
    }
}
