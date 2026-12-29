//! Layout only: every handler calls a method of [`AppView`].

use chrono::{DateTime, Local};
use gpui::prelude::*;
use gpui::{
    AnyElement, ClipboardItem, Context, Div, ExternalPaths, FontWeight, MouseButton, SharedString, Window, div, list,
    px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::Input;
use gpui_component::scroll::ScrollableElement;
use gpui_component::slider::Slider;
use gpui_component::switch::Switch;
use gpui_component::tooltip::Tooltip;
use gpui_component::{Disableable, Selectable, Sizable};
use sleep_media_audio::{Control, Extension, Track};
use sleep_media_video::{Input as PanelInput, Item, Section, Sharer};
use sleep_protocol::*;
use sleep_ui::{avatar, color, empty, icon, icon_button, person, section};

use super::{AppView, Center, Picker, Stage, TYPING_SHOWN};
use crate::backend::Command;
use crate::settings::{Heard, Volumes};

type Cx<'a> = Context<'a, AppView>;

const TRUST: &str = "Плагин получит доступ ко всему: файлам, аккаунту, разговорам. \
                     Включайте, только если доверяете автору";

/// Messages of one author closer than this share a header.
const GROUP_MS: i64 = 5 * 60 * 1000;

/// The size of a face in the strip.
const FACE: f32 = 28.0;
const STRIP_HEIGHT: f32 = 44.0;
const MENU_WIDTH: f32 = 284.0;

/// Lines longer than this are hard to read.
const READABLE: f32 = 860.0;

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Cx) -> impl IntoElement {
        self.name_topic(window, cx);
        let content = match self.stage {
            Stage::Starting => empty("Sleep", "Подключение…").into_any_element(),
            Stage::SignedOut => self.sign_in_view(cx).into_any_element(),
            Stage::Main => self.main_view(window.viewport_size().width, cx).into_any_element(),
        };
        div()
            .id("window")
            .size_full()
            .relative()
            .bg(color::ground())
            .text_color(color::text())
            .text_sm()
            .drag_over::<ExternalPaths>(|style, _, _, _| style.opacity(0.6))
            .on_drop(cx.listener(Self::drop_files))
            .child(content)
            .children(self.plugin_dialog(cx))
            // The main view has a place of its own for it.
            .children(self.notice.clone().filter(|_| self.stage != Stage::Main).map(|text| {
                div().absolute().bottom_5().left_0().right_0().flex().justify_center().child(
                    div().max_w(px(520.0)).px_4().py_2().rounded_lg().shadow_lg().bg(color::raised()).child(text),
                )
            }))
    }
}

impl AppView {
    fn sign_in_view(&self, cx: &mut Cx) -> impl IntoElement {
        let registering = self.registering;
        let field = |label: &'static str, input: Input| {
            div().flex().flex_col().gap_1().child(div().text_xs().text_color(color::muted()).child(label)).child(input)
        };
        div().size_full().flex().items_center().justify_center().child(
            div()
                .w(px(340.0))
                .flex()
                .flex_col()
                .gap_4()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(icon("moon").size_6().text_color(color::moon()))
                        .child(div().text_2xl().font_weight(FontWeight::SEMIBOLD).child("Sleep")),
                )
                .child(field("Сервер", Input::new(&self.fields.server)))
                .child(field("Логин", Input::new(&self.fields.username)))
                .child(field("Пароль", Input::new(&self.fields.password).mask_toggle()))
                .when(registering, |d| {
                    d.child(field("Приглашение (первому участнику не нужно)", Input::new(&self.fields.invite)))
                })
                .children(self.sign_in_error.clone().map(|e| div().text_color(color::danger()).child(e)))
                .child(
                    Button::new("sign-in")
                        .primary()
                        .label(if registering { "Создать аккаунт" } else { "Войти" })
                        .loading(self.busy)
                        .on_click(cx.listener(|this, _, _, cx| this.sign_in(cx))),
                )
                .child(
                    Button::new("toggle-register")
                        .ghost()
                        .label(if registering {
                            "Уже есть аккаунт"
                        } else {
                            "Создать аккаунт"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.registering = !this.registering;
                            this.sign_in_error = None;
                            cx.notify();
                        })),
                ),
        )
    }

    // ---- over everything ----

    fn drop_files(&mut self, files: &ExternalPaths, _: &mut Window, cx: &mut Cx) {
        self.open_plugin_files(files.paths().to_vec(), cx);
    }

    /// Asks about a plugin file, then about a restart if one is needed.
    fn plugin_dialog(&self, cx: &mut Cx) -> Option<Div> {
        let muted = |text: String| div().text_color(color::muted()).child(text);
        let title = |text: String| div().text_lg().font_weight(FontWeight::SEMIBOLD).child(text);
        let card = div()
            .w(px(420.0))
            .p_5()
            .flex()
            .flex_col()
            .gap_3()
            .rounded_lg()
            .shadow_lg()
            .border_1()
            .border_color(color::line())
            .bg(color::panel());
        let buttons = div().pt_2().flex().justify_end().gap_2();
        let card = if let Some(name) = &self.installing {
            card.child(title(format!("Устанавливаю «{name}»…")))
        } else if let Some(offer) = self.offers.front() {
            let manifest = &offer.package.manifest;
            let (question, version, yes) = match &offer.installed {
                Some(old) => ("Обновить", format!("{old} → {}", manifest.version), "Доверяю, обновить"),
                None => ("Установить", format!("Версия {}", manifest.version), "Доверяю, установить"),
            };
            card.child(title(format!("{question} плагин «{}»?", manifest.name)))
                .children((!manifest.about.is_empty()).then(|| div().child(manifest.about.clone())))
                .child(muted(version))
                .child(div().text_color(color::moon()).child(TRUST))
                .child(
                    buttons
                        .child(Button::new("plugin-no").outline().label("Отмена").on_click(cx.listener(
                            |this, _, _, cx| {
                                this.offers.pop_front();
                                cx.notify();
                            },
                        )))
                        .child(Button::new("plugin-yes").primary().label(yes).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.accept_plugin(cx);
                                cx.notify();
                            },
                        ))),
                )
        } else if self.restarting {
            let about = if self.voice.is_some() {
                "Новая версия плагина заработает после перезапуска. Вы выйдете из голосового канала"
            } else {
                "Новая версия плагина заработает после перезапуска"
            };
            card.child(title("Перезапустить Sleep?".into())).child(muted(about.into())).child(
                buttons
                    .child(Button::new("restart-later").outline().label("Позже").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.restarting = false;
                            cx.notify();
                        },
                    )))
                    .child(
                        Button::new("restart-now").primary().label("Перезапустить").on_click(|_, _, cx| cx.restart()),
                    ),
            )
        } else {
            return None;
        };
        // It covers the window, so it has to take files, too.
        let shade =
            div().absolute().inset_0().occlude().bg(gpui::black().opacity(0.5)).on_drop(cx.listener(Self::drop_files));
        Some(shade.flex().items_center().justify_center().child(card))
    }

    // ---- the middle: what we read or watch ----

    /// Channels and chat share one pane. Switching between them never resizes the video.
    fn main_view(&mut self, width: gpui::Pixels, cx: &mut Cx) -> Div {
        if self.center != Center::SharePicker {
            self.picker = None;
        }
        let wide = width > px(1080.0);
        let native_video = self.native.is_some() && self.center == Center::Content && self.watching.is_some();
        let menu = self.participant_menu(cx).map(|menu| {
            let left = if native_video {
                width - px(MENU_WIDTH + 10.0)
            } else {
                (self.menu_x - px(MENU_WIDTH / 2.0)).clamp(px(8.0), width - px(MENU_WIDTH + 8.0))
            };
            menu.absolute().left(left).bottom(px(STRIP_HEIGHT + 4.0))
        });
        let body = match (self.center, self.watching) {
            (Center::Settings, _) => Some(self.settings_view(cx).into_any_element()),
            (Center::SharePicker, _) => Some(self.picker_view(cx).into_any_element()),
            (Center::People, _) => Some(self.members_view(cx).into_any_element()),
            (Center::Files(id), _) => Extension::find(id).map(|e| self.files_view(e, cx).into_any_element()),
            (Center::Content, Some(user)) => Some(self.screen_view(user, cx).into_any_element()),
            (Center::Content, None) => None,
        };
        let chat_hidden = self.panel_hidden();
        let split = body.is_some();
        let middle = div()
            .size_full()
            .flex()
            .children(body.map(|body| div().flex_1().min_w_0().h_full().child(body)))
            // A native video layer would cover an overlay. Keep the menu in the chat column.
            .when(split && native_video && chat_hidden && menu.is_some(), |d| {
                d.child(div().flex_none().w(px(MENU_WIDTH + 20.0)))
            })
            .when(!split || !chat_hidden, |d| {
                d.child(
                    div()
                        .h_full()
                        .min_w_0()
                        .map(|d| {
                            if split {
                                d.flex_none()
                                    .w(px(if wide { 320.0 } else { 304.0 }))
                                    .border_l_1()
                                    .border_color(color::line())
                            } else {
                                d.flex_1()
                            }
                        })
                        .map(|d| {
                            if self.selected.is_some() {
                                d.child(self.chat_view(cx))
                            } else {
                                d.child(self.channels(split, cx))
                            }
                        }),
                )
            });
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .child(self.top_bar(cx))
            .when(!self.online, |d| {
                d.child(div().px_4().py_1().text_xs().text_color(color::moon()).child("Нет связи, переподключаюсь…"))
            })
            .children(self.adding.then(|| self.adding_row(cx)))
            .children(self.invite.clone().map(|code| self.invite_card(code, cx)))
            .child(div().flex_1().min_h_0().child(middle))
            // In the flow, not above it: nothing can cover a screen that a plugin draws.
            .children(
                self.notice.clone().map(|text| {
                    div().flex_none().mx_4().my_2().px_4().py_2().rounded_lg().bg(color::raised()).child(text)
                }),
            )
            .child(self.strip(wide, cx))
            .children(menu)
    }

    fn top_bar(&self, cx: &mut Cx) -> impl IntoElement {
        let host = self.settings.server.split("://").last().unwrap_or_default().to_owned();
        let handle = |id: &'static str| {
            div().id(id).h(px(48.0)).when(cfg!(target_os = "macos"), |d| {
                d.on_mouse_down(MouseButton::Left, |event, window, _| {
                    if event.click_count == 2 {
                        window.titlebar_double_click();
                    } else {
                        window.start_window_move();
                    }
                })
            })
        };
        div()
            .flex_none()
            // The system draws the window's buttons here on macOS.
            .pl(px(if cfg!(target_os = "macos") { 88.0 } else { 16.0 }))
            .pr_3()
            .bg(color::panel())
            .border_b_1()
            .border_color(color::line())
            .flex()
            .items_start()
            .child(
                handle("server")
                    .flex_none()
                    .max_w(px(180.0))
                    .pr_5()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_color(color::muted())
                    .child(icon("moon").size_4().flex_none().text_color(color::moon()))
                    .child(div().min_w_0().truncate().child(host)),
            )
            .when(self.selected.is_some(), |d| {
                let unread = self.model.unread.len();
                let label =
                    if unread == 0 { "← Каналы".to_owned() } else { format!("← Каналы · {unread}") };
                d.child(
                    div().h(px(48.0)).flex_none().flex().items_center().pr_3().child(
                        Button::new("back-to-channels")
                            .small()
                            .outline()
                            .label(label)
                            .accessibility_label("Назад к каналам")
                            .on_click(cx.listener(|this, _, _, cx| this.show_channels(cx))),
                    ),
                )
            })
            .children(self.selected.and_then(|id| self.model.channel(id)).map(|c| {
                div()
                    .h(px(48.0))
                    .min_w_0()
                    .flex()
                    .gap_2()
                    .items_center()
                    .text_color(color::moon())
                    .child(icon("hash").size_4().flex_none())
                    .child(
                        div()
                            .min_w_0()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(full_name("current-topic", c.name.clone())),
                    )
            }))
            .child(handle("handle").flex_1().min_w(px(24.0)))
            .child(
                div()
                    .h(px(48.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_1()
                    .when(self.watching.is_some() && self.center == Center::Content, |d| {
                        d.child(
                            Button::new("toggle-chat")
                                .small()
                                .ghost()
                                .label(match (self.chat_hidden, self.selected.is_some()) {
                                    (true, true) => "Показать чат",
                                    (false, true) => "Скрыть чат",
                                    (true, false) => "Показать каналы",
                                    (false, false) => "Скрыть каналы",
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.chat_hidden = !this.chat_hidden;
                                    this.open_history();
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        Button::new("everybody")
                            .small()
                            .outline()
                            .icon(icon("users"))
                            .label(if self.center == Center::People {
                                "Закрыть список"
                            } else {
                                "Участники сервера"
                            })
                            .tooltip(if self.center == Center::People {
                                "Закрыть список участников"
                            } else if self.watching.is_some() {
                                "Открыть список и голосовые комнаты на месте трансляции"
                            } else {
                                "Кто в сети и в какой комнате"
                            })
                            .selected(self.center == Center::People)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.center =
                                    if this.center == Center::People { Center::Content } else { Center::People };
                                cx.notify();
                            })),
                    )
                    .when(self.model.my_role().can_manage_channels(), |d| {
                        d.child(
                            icon_button(
                                "add",
                                if self.adding { "x" } else { "plus" },
                                if self.adding {
                                    "Закрыть меню создания"
                                } else {
                                    "Создать комнату, тему или приглашение"
                                },
                            )
                            .small()
                            .outline()
                            .label(if self.adding { "Закрыть" } else { "Создать ▾" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.adding = !this.adding;
                                this.creating = None;
                                cx.notify();
                            })),
                        )
                    })
                    .child(icon_button("settings", "settings", "Настройки").on_click(cx.listener(|this, _, _, cx| {
                        if this.center == Center::Settings {
                            this.center = Center::Content;
                        } else {
                            this.open_settings();
                        }
                        cx.notify();
                    }))),
            )
    }

    fn adding_row(&self, cx: &mut Cx) -> impl IntoElement {
        let row = div().flex_none().px_4().pb_3().flex().items_center().gap_2();
        if let Some(kind) = self.creating {
            let title = if kind == ChannelKind::Voice { "Новая комната" } else { "Новая тема" };
            return row
                .child(div().flex_none().text_color(color::muted()).child(title))
                .child(div().flex_1().child(Input::new(&self.fields.channel).small()));
        }
        let new = |id, label, kind| {
            Button::new(id).small().outline().label(label).on_click(cx.listener(move |this, _, window, cx| {
                this.creating = Some(kind);
                this.fields.channel.update(cx, |s, cx| s.focus(window, cx));
                cx.notify();
            }))
        };
        row.child(new("new-room", "Создать комнату…", ChannelKind::Voice))
            .child(new("new-topic", "Создать тему…", ChannelKind::Text))
            .when(self.model.my_role().can_invite(), |d| d.child(self.invite_button(cx)))
    }

    fn invite_button(&self, cx: &mut Cx) -> Button {
        Button::new("invite")
            .small()
            .outline()
            .icon(icon("user-plus"))
            .label("Создать приглашение")
            .disabled(self.invite.is_some())
            .on_click(cx.listener(|this, _, _, cx| {
                this.adding = false;
                this.backend.send(Command::CreateInvite);
                cx.notify();
            }))
    }

    fn invite_card(&self, code: String, cx: &mut Cx) -> impl IntoElement {
        let copy = code.clone();
        div()
            .flex_none()
            .mx_4()
            .mb_3()
            .px_3()
            .py_2()
            .rounded_lg()
            .bg(color::raised())
            .flex()
            .items_center()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_xs().text_color(color::muted()).child("Приглашение на одного человека"))
                    .child(div().text_color(color::moon()).child(code)),
            )
            .child(Button::new("copy-invite").small().label("Скопировать и закрыть").on_click(cx.listener(
                move |this, _, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                    this.invite = None;
                    cx.notify();
                },
            )))
    }

    /// A screen, and below it what belongs to it: nothing can lie over the picture.
    fn screen_view(&mut self, user: UserId, cx: &mut Cx) -> impl IntoElement + use<> {
        let title = match &self.picture {
            Some((width, height)) => format!("{} · {width}×{height}", self.model.name(user)),
            None => self.model.name(user).to_owned(),
        };
        let volume = self.volume(user, Heard::Screen, cx).into_any_element();
        let picture = self
            .image
            .clone()
            .map(|i| gpui::img(i).object_fit(gpui::ObjectFit::Contain).size_full().into_any_element());
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .bg(gpui::black())
                    .children(self.native.clone())
                    .children(picture)
                    .when(self.picture.is_none(), |d| {
                        d.child(div().absolute().inset_0().child(empty("", "Ждём картинку…")))
                    }),
            )
            .child(
                div()
                    .h(px(40.0))
                    .flex_none()
                    .px_4()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(icon("monitor-up").size_4().flex_none().text_color(color::moon()))
                    .child(div().flex_1().min_w_0().child(full_name("screen-name", title)))
                    .child(icon("volume-2").size_3p5().flex_none().text_color(color::faint()))
                    .child(div().flex_none().text_xs().text_color(color::muted()).child("Звук стрима"))
                    .child(div().w(px(150.0)).flex_none().child(volume))
                    .child(
                        icon_button("stop-watching", "x", "Закрыть просмотр")
                            .small()
                            .label("Закрыть просмотр")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.stop_watching(cx);
                                cx.notify();
                            })),
                    ),
            )
    }

    /// Everybody on the server.
    fn members_view(&self, cx: &mut Cx) -> impl IntoElement {
        let actions = div()
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .when(self.model.my_role().can_invite() && !self.adding, |d| d.child(self.invite_button(cx)))
            .child(self.close_button(cx));
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.header("Участники сервера", Some(actions.into_any_element())))
            .child(
                div()
                    .id("members")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_4()
                    .py_3()
                    .flex()
                    .flex_col()
                    .gap_5()
                    .children(self.members(true))
                    .children(self.members(false)),
            )
    }

    fn members(&self, online: bool) -> Option<Div> {
        let person = |u: &User| {
            let role = match u.role {
                Role::Owner => Some("владелец"),
                Role::Admin => Some("админ"),
                Role::Member => None,
            };
            let me = Some(u.id) == self.model.me;
            let name = if me { format!("{} (вы)", u.display_name) } else { u.display_name.clone() };
            let room =
                self.model.voice.get(&u.id).and_then(|v| self.model.channel(v.channel_id)).map(|c| c.name.clone());
            div()
                .max_w_full()
                .flex()
                .items_center()
                .gap_3()
                .when(!online, |d| d.opacity(0.45))
                .child(avatar(&u.display_name, u.id.0, 28.0, false))
                .child(div().min_w_0().child(full_name(("member", u.id.0 as usize), name)))
                .children(room.map(|r| div().min_w_0().truncate().text_xs().text_color(color::moon()).child(r)))
                .children(role.map(|r| div().flex_none().text_xs().text_color(color::faint()).child(r)))
        };
        let members = self.model.members().into_iter();
        let people: Vec<_> = members.filter(|u| self.model.online.contains(&u.id) == online).map(person).collect();
        (!people.is_empty()).then(|| {
            let title =
                section(if online { "В сети" } else { "Не в сети" }).flex().child(format!(" · {}", people.len()));
            div().flex().flex_col().gap_2().child(title).children(people)
        })
    }

    // ---- below: rooms, people and our own switches ----

    /// Keep the call controls below both the chat and the native video surface.
    fn strip(&self, wide: bool, cx: &mut Cx) -> impl IntoElement {
        let room = self
            .voice
            .as_ref()
            .and_then(|v| self.model.channel(v.channel).map(|c| self.room(c, !v.connected, wide, cx)));
        div()
            .flex_none()
            .h(px(STRIP_HEIGHT))
            .px_3()
            .bg(color::panel())
            .border_t_1()
            .border_color(color::line())
            .flex()
            .items_center()
            .gap_3()
            .child(div().flex_none().flex().gap_1().child(self.sound_switches(cx)).child(self.room_switches(cx)))
            .when(room.is_some(), |d| d.child(div().flex_none().w(px(1.0)).h_5().bg(color::line())))
            .child(div().flex_1().min_w_0().children(room))
            .when(self.voice.is_some(), |d| {
                d.child(
                    icon_button("leave", "phone-off", "Выйти из комнаты")
                        .label("Выйти из комнаты")
                        .danger()
                        .on_click(cx.listener(|this, _, _, _| this.backend.send(Command::LeaveVoice))),
                )
            })
    }

    fn channels(&self, split: bool, cx: &mut Cx) -> impl IntoElement {
        let rooms = self.rooms();
        let topics = self.model.channels.len() - rooms.len();
        let unread = self.model.unread.len();
        let heading = |kind, title, count: usize, cx: &Cx| {
            let collapsed = split && self.collapsed == Some(kind);
            section(title)
                .id(title)
                .flex_none()
                .h_6()
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .rounded_md()
                .child(count.to_string())
                .when(kind == ChannelKind::Text && unread > 0, |d| {
                    d.child(div().text_color(color::moon()).child(format!("Новых · {unread}")))
                })
                .child(div().flex_1())
                .when(split, |d| {
                    d.cursor_pointer()
                        .hover(|s| s.bg(color::raised()).text_color(color::text()))
                        .child(icon(if collapsed { "arrow-down" } else { "arrow-up" }).size_3())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.collapsed = (!collapsed).then_some(kind);
                            cx.notify();
                        }))
                })
        };
        let group = || div().min_h_0().min_w_0().flex().flex_col().gap_1();
        let show_topics = !split || rooms.is_empty() || self.collapsed != Some(ChannelKind::Text);
        let show_rooms = !split || self.collapsed != Some(ChannelKind::Voice);
        div().size_full().flex().justify_center().when(split, |d| d.bg(color::panel())).child(
            div()
                .size_full()
                .max_w(px(READABLE))
                .flex()
                .map(|d| if split { d.flex_col().p_2().gap_1() } else { d.p_4().gap_4() })
                .child(
                    group()
                        .when(show_topics, |d| d.flex_1())
                        .child(heading(ChannelKind::Text, "Темы", topics, cx))
                        .when(show_topics, |d| d.child(self.topics(cx))),
                )
                .when(!rooms.is_empty(), |d| {
                    let divider =
                        div().flex_none().bg(color::line()).map(|d| if split { d.h(px(1.0)) } else { d.w(px(1.0)) });
                    d.child(divider).child(
                        group()
                            .when(!split || !show_topics, |d| d.flex_1())
                            .when(split && show_topics, |d| d.max_h(gpui::relative(0.52)))
                            .child(heading(ChannelKind::Voice, "Голосовые комнаты", rooms.len(), cx))
                            .when(show_rooms, |d| d.child(self.voice_list(rooms, cx))),
                    )
                }),
        )
    }

    fn voice_list(&self, rooms: Vec<Channel>, cx: &mut Cx) -> impl IntoElement + use<> {
        const ROOM: f32 = 32.0;
        const MEMBER: f32 = 25.0;
        let height = ROOM * rooms.len() as f32 + MEMBER * self.model.voice.len() as f32;
        div()
            .min_h_0()
            .h(px(height))
            .flex()
            .flex_col()
            .children(rooms.into_iter().map(|c| {
                let id = c.id;
                let mine = self.voice.as_ref().is_some_and(|v| v.channel == id);
                let people = self.model.participants(id);
                let count = people.len();
                let header = div()
                    .id(("voice", id.0 as usize))
                    .group(channel_group(id))
                    .flex_none()
                    .h(px(ROOM))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .rounded_md()
                    .cursor_pointer()
                    .text_color(if mine { color::voice() } else { color::muted() })
                    .hover(|s| s.bg(color::raised()).text_color(color::text()))
                    .child(icon("volume-2").size_4().flex_none())
                    .child(div().flex_1().min_w_0().child(full_name(("voice-name", id.0 as usize), c.name.clone())))
                    .when(count > 0, |d| d.child(div().text_xs().text_color(color::voice()).child(count.to_string())))
                    .children(self.bin(&c, cx))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.join_voice(id);
                        cx.notify();
                    }));
                div().flex_none().flex().flex_col().child(header).children(people.into_iter().map(|p| {
                    let user = p.user_id;
                    let name = self.model.name(user).to_owned();
                    let speaking = self.model.speaking.contains(&user);
                    let row = div()
                        .id(("room-person", user.0 as usize))
                        .h(px(MEMBER))
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap_2()
                        .pl_7()
                        .pr_2()
                        .rounded_md()
                        .text_xs()
                        .text_color(if speaking { color::voice() } else { color::text() })
                        .child(avatar(&name, user.0, 20.0, speaking))
                        .child(div().flex_1().min_w_0().truncate().child(if Some(user) == self.model.me {
                            format!("{name} (вы)")
                        } else {
                            name
                        }))
                        .when(p.sharing, |d| {
                            d.child(icon("monitor-up").size_3p5().text_color(if self.watching == Some(user) {
                                color::voice()
                            } else {
                                color::moon()
                            }))
                        })
                        .when(p.muted || p.deafened, |d| {
                            d.child(
                                icon(if p.deafened { "headphone-off" } else { "mic-off" })
                                    .size_3p5()
                                    .text_color(color::danger()),
                            )
                        });
                    self.participant_actions(row, p, mine, cx)
                }))
            }))
            .overflow_y_scrollbar()
    }

    fn rooms(&self) -> Vec<Channel> {
        self.model.channels.iter().filter(|c| c.kind == ChannelKind::Voice).cloned().collect()
    }

    fn room(&self, channel: &Channel, connecting: bool, wide: bool, cx: &mut Cx) -> impl IntoElement + use<> {
        let id = channel.id;
        let people = self.model.participants(id);
        let show_hint = (1..=4).contains(&people.len());
        let show_names = wide && show_hint;
        let places = people.into_iter().map(|p| self.participant(p, show_names, cx));
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(icon("volume-2").size_4().flex_none().text_color(if connecting {
                color::moon()
            } else {
                color::voice()
            }))
            .child(div().flex_none().max_w(px(155.0)).child(full_name(
                ("shown-room", id.0 as usize),
                if connecting { format!("Подключение… {}", channel.name) } else { channel.name.clone() },
            )))
            .child(
                div()
                    .id("places")
                    .flex_1()
                    .min_w_0()
                    .overflow_x_scroll()
                    .flex()
                    .items_center()
                    .gap_1()
                    .children(places)
                    .when(show_hint, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .ml_2()
                                .flex()
                                .gap_1()
                                .items_center()
                                .text_xs()
                                .text_color(color::muted())
                                .child(icon("mouse-right").size_4())
                                .child("ПКМ по аватару — меню"),
                        )
                    }),
            )
    }

    fn participant(&self, p: VoiceState, show_names: bool, cx: &mut Cx) -> impl IntoElement + use<> {
        let user = p.user_id;
        let me = Some(user) == self.model.me;
        let name = self.model.name(user).to_owned();
        let state = match p {
            VoiceState { deafened: true, .. } => Some("headphone-off"),
            VoiceState { muted: true, .. } => Some("mic-off"),
            _ => None,
        };
        let watching = self.watching == Some(user);
        let face = div()
            .relative()
            .child(avatar(&name, user.0, FACE, self.model.speaking.contains(&user)))
            .when(p.sharing, |d| {
                d.child(
                    div()
                        .absolute()
                        .left(px(-4.0))
                        .bottom(px(-2.0))
                        .size(px(16.0))
                        .rounded_md()
                        .bg(if watching { color::voice() } else { color::moon() })
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon("monitor-up").size_3().text_color(color::panel())),
                )
            })
            .children(state.map(|symbol| {
                div()
                    .absolute()
                    .right(px(-4.0))
                    .bottom(px(-2.0))
                    .size(px(17.0))
                    .rounded_full()
                    .bg(color::panel())
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(symbol).size_3().text_color(color::danger()))
            }));
        let row = div()
            .id(("person", user.0 as usize))
            .flex_none()
            .flex()
            .items_center()
            .h_8()
            .px_1()
            .gap_2()
            .rounded_md()
            .child(face)
            .when(show_names, |d| {
                d.child(div().max_w(px(66.0)).truncate().text_xs().child(if me { "Вы".to_owned() } else { name }))
            });
        self.participant_actions(row, p, true, cx)
    }

    fn participant_actions(
        &self,
        row: gpui::Stateful<Div>,
        p: VoiceState,
        mine: bool,
        cx: &mut Cx,
    ) -> impl IntoElement + use<> {
        let user = p.user_id;
        let name = self.model.name(user);
        let me = Some(user) == self.model.me;
        let watching = self.watching == Some(user);
        let tooltip = match (mine, me, p.sharing, watching) {
            (false, _, true, _) => format!("{name} · Показывает экран"),
            (false, _, _, _) => name.to_owned(),
            (_, true, _, _) => "Вы · Микрофон, звук и экран · ПКМ".to_owned(),
            (_, _, _, true) => format!("{name} · Просмотр и громкость · ПКМ"),
            (_, _, true, _) => format!("{name} · Смотреть экран и настроить звук · ПКМ"),
            _ => format!("{name} · Настроить громкость · ПКМ"),
        };
        row.tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx)).when(mine, |d| {
            let open = move |this: &mut Self, event: &gpui::MouseDownEvent, window: &mut Window, cx: &mut Cx| {
                this.tuned = Some(user);
                this.menu_x = event.position.x;
                this.menu_focus.focus(window, cx);
                cx.notify();
            };
            d.cursor_pointer()
                .when(self.tuned == Some(user), |d| d.bg(color::raised()))
                .hover(|s| s.bg(color::raised()))
                .on_mouse_down(MouseButton::Right, cx.listener(open))
                .on_mouse_down(MouseButton::Left, cx.listener(open))
        })
    }

    /// What of somebody can be made louder or quieter. Of our own sounds, we hear the clips.
    fn heard(&self, p: VoiceState) -> Vec<(Heard, &'static str, &'static str)> {
        let mine = Some(p.user_id) == self.model.me;
        [
            (Heard::Voice, "volume-2", "Голос", !mine),
            (Heard::Sounds, "music", "Саундпад", !mine || !self.settings.with_files().is_empty()),
            (Heard::Screen, "monitor-up", "Стрим", !mine && p.sharing),
        ]
        .into_iter()
        .filter(|(.., shown)| *shown)
        .map(|(heard, symbol, label, _)| (heard, symbol, label))
        .collect()
    }

    fn participant_menu(&mut self, cx: &mut Cx) -> Option<Div> {
        let voice = self.voice.as_ref()?;
        let state = *self.model.voice.get(&self.tuned?).filter(|v| v.channel_id == voice.channel)?;
        let user = state.user_id;
        let me = Some(user) == self.model.me;
        let watching = self.watching == Some(user);
        let name = self.model.name(user).to_owned();
        let mut menu = div()
            .w(px(MENU_WIDTH))
            .occlude()
            .track_focus(&self.menu_focus)
            .bg(color::panel())
            .border_1()
            .border_color(color::line())
            .shadow_lg()
            .rounded_lg()
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.tuned = None;
                cx.notify();
            }))
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.tuned = None;
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(avatar(&name, user.0, 24.0, self.model.speaking.contains(&user)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(full_name("tuned-name", if me { format!("{name} (вы)") } else { name })),
                    )
                    .child(icon_button("tuned-close", "x", "Закрыть").small().on_click(cx.listener(
                        |this, _, _, cx| {
                            this.tuned = None;
                            cx.notify();
                        },
                    ))),
            );
        // A flexible trailing child keeps the icon and label left-aligned in full-width buttons.
        let action = |id: &'static str| Button::new(id).small().child(div().flex_1());
        if me {
            let quiet = self.muted || self.deafened;
            menu = menu
                .child(
                    action("my-mic")
                        .ghost()
                        .icon(icon(if quiet { "mic-off" } else { "mic" }))
                        .label(if quiet {
                            "Включить микрофон"
                        } else {
                            "Выключить микрофон"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_muted();
                            cx.notify();
                        })),
                )
                .child(
                    action("my-audio")
                        .ghost()
                        .icon(icon(if self.deafened { "headphone-off" } else { "headphones" }))
                        .label(if self.deafened { "Включить звук" } else { "Выключить звук" })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_deafened();
                            cx.notify();
                        })),
                )
                .child(
                    action("my-screen")
                        .outline()
                        .icon(icon(if voice.sharing { "monitor-off" } else { "monitor-up" }))
                        .label(if voice.sharing {
                            "Остановить показ"
                        } else {
                            "Показать экран…"
                        })
                        .disabled(!voice.connected && !voice.sharing)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.tuned = None;
                            this.toggle_share();
                            cx.notify();
                        })),
                );
        } else if state.sharing {
            let close = watching && self.center == Center::Content;
            menu = menu.child(
                action("watch-screen")
                    .outline()
                    .icon(icon(if close { "monitor-off" } else { "monitor-up" }))
                    .label(if close {
                        "Закрыть просмотр"
                    } else if watching {
                        "Вернуться к экрану"
                    } else {
                        "Смотреть экран"
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.tuned = None;
                        if close {
                            this.stop_watching(cx);
                        } else if watching {
                            this.center = Center::Content;
                        } else {
                            this.watch(user, window, cx);
                        }
                        cx.notify();
                    })),
            );
        }
        let tracks = self.heard(state);
        if !tracks.is_empty() {
            menu = menu.child(section("Громкость у вас").border_t_1().border_color(color::line()).pt_2());
            for (heard, symbol, label) in tracks {
                menu = menu.child(self.fader_row(user, heard, symbol, label, cx));
            }
        }
        Some(menu)
    }

    /// Always at the same place, so that the microphone is found without looking.
    fn sound_switches(&self, cx: &mut Cx) -> impl IntoElement {
        let quiet = self.muted || self.deafened;
        let mute = icon_button(
            "mute",
            if quiet { "mic-off" } else { "mic" },
            if quiet { "Включить микрофон" } else { "Выключить микрофон" },
        )
        .map(|b| if quiet { b.danger() } else { b.outline() })
        .on_click(cx.listener(|this, _, _, cx| {
            this.toggle_muted();
            cx.notify();
        }));
        let deafen = icon_button(
            "deafen",
            if self.deafened { "headphone-off" } else { "headphones" },
            if self.deafened { "Включить звук" } else { "Выключить звук" },
        )
        .map(|b| if self.deafened { b.danger() } else { b.outline() })
        .on_click(cx.listener(|this, _, _, cx| {
            this.toggle_deafened();
            cx.notify();
        }));
        div().flex_none().flex().gap_1().child(mute).child(deafen)
    }

    fn room_switches(&self, cx: &mut Cx) -> impl IntoElement {
        let row = div().flex_none().flex().items_center().gap_1();
        let Some(voice) = &self.voice else { return row };
        let share = if voice.sharing {
            icon_button("share", "monitor-off", "Остановить показ").danger()
        } else {
            icon_button("share", "monitor-up", "Показать экран…").outline().disabled(!voice.connected)
        }
        .on_click(cx.listener(|this, _, _, cx| {
            this.toggle_share();
            cx.notify();
        }));
        let files: Vec<_> = self
            .settings
            .with_files()
            .into_iter()
            .map(|extension| {
                icon_button(extension.id, "music", extension.name)
                    .outline()
                    .selected(self.center == Center::Files(extension.id))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_files(extension);
                        cx.notify();
                    }))
            })
            .collect();
        row.child(share).children(files)
    }

    /// Deletes a room or a topic with the second click.
    fn bin(&self, channel: &Channel, cx: &mut Cx) -> Option<impl IntoElement + use<>> {
        let id = channel.id;
        let deleting = self.deleting == Some(id);
        self.model.my_role().can_manage_channels().then(|| {
            let tooltip =
                if deleting { "Нажмите ещё раз, чтобы удалить" } else { "Удалить" };
            div().flex_none().when(!deleting, |d| d.invisible().group_hover(channel_group(id), |s| s.visible())).child(
                icon_button(("delete-channel", id.0 as usize), "trash", tooltip)
                    .xsmall()
                    .when(deleting, |b| b.danger())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.delete_channel(id);
                        cx.notify();
                    })),
            )
        })
    }

    fn header(&self, title: impl Into<SharedString>, close: Option<AnyElement>) -> impl IntoElement {
        div()
            .h(px(44.0))
            .flex_none()
            .px_4()
            .flex()
            .items_center()
            .justify_between()
            .child(div().truncate().text_lg().font_weight(FontWeight::SEMIBOLD).child(title.into()))
            .children(close)
    }

    fn close_button(&self, cx: &mut Cx) -> AnyElement {
        let label = match (self.center, self.watching) {
            (Center::SharePicker, _) => "Отмена",
            (_, Some(_)) => "← К трансляции",
            _ => "Закрыть",
        };
        Button::new("close")
            .small()
            .outline()
            .label(label)
            .on_click(cx.listener(|this, _, _, cx| {
                this.center = Center::Content;
                cx.notify();
            }))
            .into_any_element()
    }

    // ---- the conversation in writing ----

    fn topics(&self, cx: &mut Cx) -> impl IntoElement {
        let topics = self.model.channels.iter().filter(|c| c.kind == ChannelKind::Text).map(|c| {
            let id = c.id;
            let draft = self.drafts.contains_key(&id);
            let unread = self.model.unread.contains(&id);
            let name = c.name.clone();
            div()
                .id(("topic", id.0 as usize))
                .group(channel_group(id))
                .flex_none()
                .h(px(30.0))
                .w_full()
                .flex()
                .items_center()
                .gap_1p5()
                .cursor_pointer()
                .text_color(if unread { color::text() } else { color::muted() })
                .hover(|s| s.text_color(color::text()).bg(color::raised()))
                .tooltip(move |window, cx| Tooltip::new(name.clone()).build(window, cx))
                .rounded_md()
                .px_2()
                .child(icon("hash").size_4().flex_none())
                .child(div().min_w_0().flex_1().truncate().child(c.name.clone()))
                .when(unread, |d| d.child(div().size(px(7.0)).flex_none().rounded_full().bg(color::moon())))
                .when(draft, |d| d.child(div().text_xs().text_color(color::moon()).child("Черновик")))
                .children(self.bin(c, cx))
                .on_click(cx.listener(move |this, _, window, cx| this.select(id, window, cx)))
        });
        div().min_w_0().flex().flex_1().min_h_0().flex_col().children(topics).overflow_y_scrollbar()
    }

    fn chat_view(&self, cx: &mut Cx) -> impl IntoElement {
        let channel = self.selected.and_then(|id| self.model.channel(id));
        let Some(channel) = channel else {
            return div().size_full().child(empty("Тем пока нет", "Их создаёт владелец или администратор"));
        };
        let loaded = self.model.histories.get(&channel.id).is_some_and(|h| h.loaded);
        let messages = if self.listed.is_empty() {
            let (title, hint) = if loaded {
                ("Пока тихо", "Напишите первое сообщение")
            } else {
                ("", "Загрузка…")
            };
            empty(title, hint).into_any_element()
        } else {
            let view = cx.entity();
            list(self.list.clone(), move |index, _, cx| view.update(cx, |this, cx| this.message_row(index, cx)))
                .size_full()
                .into_any_element()
        };
        let typing: Vec<_> = self
            .typing
            .iter()
            .filter(|(_, (c, at))| *c == channel.id && at.elapsed() < TYPING_SHOWN)
            .map(|(user, _)| self.model.name(*user))
            .collect();
        let typing = match typing.as_slice() {
            [] => String::new(),
            [one] => format!("{one} печатает…"),
            many => format!("{} печатают…", many.join(", ")),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(div().flex_1().min_h_0().pb_2().child(messages))
            .child(
                column()
                    .px_4()
                    .pt_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.fields.message)))
                    .child(
                        Button::new("send")
                            .primary()
                            .icon(icon("arrow-up"))
                            .tooltip("Отправить")
                            .accessibility_label("Отправить")
                            .on_click(cx.listener(|this, _, window, cx| this.send_message(window, cx))),
                    ),
            )
            .child(column().h_6().px_4().text_xs().text_color(color::muted()).child(typing))
    }

    fn message_row(&mut self, index: usize, cx: &mut Cx) -> AnyElement {
        let history = self.selected.and_then(|c| self.model.histories.get(&c));
        let Some((history, m)) = history.and_then(|h| Some((h, h.messages.get(index)?))) else {
            return div().into_any_element();
        };
        let previous = index.checked_sub(1).and_then(|i| history.messages.get(i));
        let grouped = previous.is_some_and(|p| p.author_id == m.author_id && m.created_at - p.created_at < GROUP_MS);
        let (id, author) = (m.id, m.author_id);
        let deletable = Some(author) == self.model.me || self.model.my_role().can_manage_messages();
        let name = self.model.name(author).to_owned();
        let group = SharedString::from(format!("message-{id}"));
        let tint = person(author.0);
        let body = div()
            .flex_1()
            .min_w_0()
            .when(!grouped, |d| {
                d.child(
                    div()
                        .flex()
                        .items_baseline()
                        .gap_2()
                        .child(
                            div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).text_color(tint).child(name),
                        )
                        .child(div().flex_none().text_xs().text_color(color::faint()).child(clock(m.created_at))),
                )
            })
            .child(div().pt(px(2.0)).child(m.content.clone()))
            .when(m.edited_at.is_some(), |d| d.child(div().text_xs().text_color(color::faint()).child("изменено")));
        let row = column()
            .id(("message", id.0 as usize))
            .group(group.clone())
            .px_4()
            // Padding, not margin: the list measures rows without margins.
            .pt(px(if grouped { 0.0 } else { 14.0 }))
            .flex()
            .gap_3()
            .hover(|s| s.bg(color::raised().opacity(0.35)))
            .child(if grouped {
                div().w(px(32.0)).flex_none()
            } else {
                avatar(self.model.name(author), author.0, 32.0, false)
            })
            .child(body)
            .when(deletable, |d| {
                d.child(
                    div().invisible().group_hover(group, |s| s.visible()).child(
                        icon_button(("delete-message", id.0 as usize), "trash", "Удалить сообщение")
                            .xsmall()
                            .on_click(cx.listener(move |this, _, _, _| this.backend.send(Command::DeleteMessage(id)))),
                    ),
                )
            });
        // Centred here, so that the margins scroll as well.
        div().w_full().flex().child(row).into_any_element()
    }

    /// The plugin decides what can be chosen; we only draw it, and start.
    fn picker_view(&self, cx: &mut Cx) -> impl IntoElement {
        let body = match &self.picker {
            None => empty("Для демонстрации нужен видеоплагин", crate::plugins::INSTALL_VIDEO).into_any_element(),
            Some(Picker { failed: Some(e), .. }) => empty("Плагин не может показать экран", e).into_any_element(),
            Some(Picker { sections: None, .. }) => empty("", "Ищу экраны и окна…").into_any_element(),
            Some(Picker { sections: Some(sections), .. }) => div()
                .id("panel")
                .size_full()
                .overflow_y_scrollbar()
                .flex()
                .flex_col()
                .gap_4()
                .p_4()
                .children(sections.iter().enumerate().map(|(i, s)| self.panel_section(i, s, cx)))
                .into_any_element(),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.header("Демонстрация экрана", Some(self.close_button(cx))))
            .children(self.sharers(cx))
            .child(div().flex_1().min_h_0().child(body))
            .children(self.picker.as_ref().map(|picker| {
                div().flex_none().p_4().border_t_1().border_color(color::line()).flex().justify_end().child(
                    Button::new("start-share")
                        .primary()
                        .label("Начать демонстрацию")
                        .disabled(picker.stream.is_none())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.start_share();
                            cx.notify();
                        })),
                )
            }))
    }

    /// Which plugin shows the screen, if there are several.
    fn sharers(&self, cx: &mut Cx) -> Option<Div> {
        let sharers = Sharer::all(&self.settings.plugins);
        let current = self.picker.as_ref()?.panel.plugin();
        let button = |sharer: Sharer| {
            let folder = sharer.plugin();
            let title = self.plugins.iter().find(|p| p.folder == folder).map_or(folder, |p| &p.title);
            choice(SharedString::from(folder), title.to_owned(), folder == current).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.open_picker(sharer);
                    cx.notify();
                },
            ))
        };
        (sharers.len() > 1)
            .then(|| div().flex_none().px_4().flex().flex_wrap().gap_2().children(sharers.into_iter().map(button)))
    }

    fn panel_section(&self, index: usize, section: &Section, cx: &mut Cx) -> Div {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .flex_none()
            .child(sleep_ui::section(section.title.clone()))
            .children(section.items.iter().enumerate().map(|(i, item)| self.panel_item((index, i), item, cx)))
    }

    fn panel_item(&self, (section, index): (usize, usize), item: &Item, cx: &mut Cx) -> AnyElement {
        let place = SharedString::from(format!("panel-{section}-{index}"));
        let name = |id: &str| SharedString::from(format!("{place}-{id}"));
        match item {
            Item::Text(text) => div().text_xs().text_color(color::muted()).child(text.clone()).into_any_element(),
            Item::Options(choices) => {
                let choices = choices.iter().map(|c| {
                    choice(name(&c.id), c.label.clone(), c.chosen).on_click(cx.listener(panel_click(c.id.clone())))
                });
                let row = div().id(place.clone()).max_h(px(150.0)).overflow_y_scroll();
                row.flex().flex_wrap().gap_2().children(choices).into_any_element()
            }
            Item::List(choices) => {
                let rows = choices.iter().map(|c| {
                    div()
                        .id(name(&c.id))
                        .flex_none()
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .when(c.chosen, |d| d.bg(color::raised()).text_color(color::moon()))
                        .hover(|s| s.bg(color::raised()))
                        .truncate()
                        .child(c.label.clone())
                        .on_click(cx.listener(panel_click(c.id.clone())))
                });
                // The rest of the panel should be in sight, too.
                div().id(place.clone()).max_h(px(180.0)).overflow_y_scroll().children(rows).into_any_element()
            }
            Item::Param { id, name, value, control } => {
                let id = id.clone();
                let set = move |this: &mut Self, value| {
                    if let Some(picker) = &this.picker {
                        picker.panel.input(id.clone(), PanelInput::Value(value));
                    }
                };
                param_row(place, name.clone(), *value, *control, set, cx).into_any_element()
            }
            Item::Button { id, label, enabled } => div()
                .flex()
                .flex_none()
                .child(
                    Button::new(place)
                        .small()
                        .outline()
                        .label(label.clone())
                        .disabled(!enabled)
                        .on_click(cx.listener(panel_click(id.clone()))),
                )
                .into_any_element(),
        }
    }

    fn settings_view(&self, cx: &mut Cx) -> impl IntoElement {
        div().size_full().flex().flex_col().child(self.header("Настройки", Some(self.close_button(cx)))).child(
            div()
                .id("settings-body")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p_5()
                .flex()
                .flex_col()
                .gap_6()
                .child(self.device_group("Микрофон", true, cx))
                .child(self.device_group("Динамики", false, cx))
                .child(self.pipeline_group(Track::Microphone, cx))
                .child(self.pipeline_group(Track::Voices, cx))
                .child(self.plugins_group(cx))
                .child(
                    div().flex().child(
                        Button::new("sign-out")
                            .icon(icon("log-out"))
                            .label("Выйти из аккаунта")
                            .on_click(cx.listener(|this, _, _, _| this.backend.send(Command::SignOut))),
                    ),
                ),
        )
    }

    /// The nodes of a track, in order.
    fn pipeline_group(&self, track: Track, cx: &mut Cx) -> impl IntoElement + use<> {
        let (title, about) = match track {
            Track::Microphone => {
                ("От микрофона до канала", "Выполняется сверху вниз, меняется сразу. Выключенный микрофон глушит всё")
            }
            Track::Voices => (
                "От канала до динамиков",
                "Обрабатывает каждого собеседника отдельно. Слышите только вы, остальным ничего не меняет",
            ),
        };
        let slots = self.settings.slots(track);
        let usable = |(i, s)| Some((i, self.settings.usable(track, s)?));
        let shown: Vec<_> = slots.iter().enumerate().filter_map(usable).collect();
        let rows: Vec<_> = shown
            .iter()
            .enumerate()
            .map(|(row, &(i, extension))| {
                let on = slots[i].on;
                let arrow = |id, name, tooltip, row: Option<usize>| {
                    let to = row.and_then(|r| shown.get(r)).map(|(i, _)| *i);
                    icon_button((id, control_id(track, i, 0)), name, tooltip).small().disabled(to.is_none()).on_click(
                        cx.listener(move |this, _, _, cx| {
                            if let Some(to) = to {
                                this.move_extension(track, i, to);
                                cx.notify();
                            }
                        }),
                    )
                };
                let warning = self.settings.misplaced(track, i).then(|| {
                    let text = "Стоит после «Только голос»: обычно это место раньше";
                    div().text_xs().text_color(color::moon()).child(text)
                });
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(color::raised())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(Switch::new(("extension", control_id(track, i, 0))).checked(on).on_click(
                                cx.listener(move |this, on: &bool, _, cx| {
                                    this.switch_extension(track, i, *on);
                                    cx.notify();
                                }),
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(extension.name)
                                    .child(div().text_xs().text_color(color::muted()).child(extension.about))
                                    .children(warning),
                            )
                            .child(arrow("extension-up", "arrow-up", "Раньше", row.checked_sub(1)))
                            .child(arrow("extension-down", "arrow-down", "Позже", Some(row + 1))),
                    )
                    .children((on && !extension.params.is_empty()).then(|| self.params(track, i, extension, cx)))
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(section(title))
            .children(rows)
            .child(div().text_xs().text_color(color::muted()).child(about))
    }

    fn plugins_group(&self, cx: &mut Cx) -> impl IntoElement {
        let rows: Vec<_> = self
            .plugins
            .iter()
            .enumerate()
            .map(|(i, plugin)| {
                let name = &plugin.folder;
                let allowed = self.settings.plugins.contains(name);
                let asking = self.trusting.as_ref() == Some(name);
                let (about, tone) = if asking {
                    (TRUST, color::moon())
                } else if self.updated.contains(name) {
                    ("Новая версия заработает после перезапуска", color::moon())
                } else if allowed {
                    ("Работает с полным доступом к компьютеру", color::muted())
                } else {
                    ("Не запущен", color::muted())
                };
                let description = (!plugin.about.is_empty())
                    .then(|| div().text_xs().text_color(color::muted()).child(plugin.about.clone()));
                let target = name.clone();
                let button = if allowed {
                    Button::new(("plugin", i)).small().outline().label("Выключить").on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.forbid_plugin(&target);
                            cx.notify();
                        },
                    ))
                } else {
                    let button = Button::new(("plugin", i)).small();
                    let button = if asking {
                        button.danger().label("Доверяю, включить")
                    } else {
                        button.outline().label("Включить")
                    };
                    button.on_click(cx.listener(move |this, _, _, cx| {
                        this.allow_plugin(target.clone(), cx);
                        cx.notify();
                    }))
                };
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(color::raised())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(plugin.title.clone())
                            .children(description)
                            .child(div().text_xs().text_color(tone).child(about)),
                    )
                    .child(button)
            })
            .collect();
        let hint = "Чтобы установить или обновить плагин, перетащите его файл .sleepplugin в окно Sleep";
        let restart = (!self.updated.is_empty()).then(|| {
            Button::new("plugins-restart").small().primary().label("Перезапустить Sleep").on_click(cx.listener(
                |this, _, _, cx| {
                    this.restarting = true;
                    cx.notify();
                },
            ))
        });
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(section("Плагины"))
            .children(rows)
            .child(div().text_xs().text_color(color::muted()).child(hint))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .children(restart)
                    .child(
                        Button::new("plugins-install")
                            .small()
                            .outline()
                            .label("Установить из файла…")
                            .on_click(cx.listener(|this, _, _, cx| this.choose_plugin_files(cx))),
                    )
                    .child(
                        Button::new("plugins-folder")
                            .small()
                            .outline()
                            .label("Открыть папку плагинов")
                            .on_click(cx.listener(|this, _, _, cx| this.open_plugins_folder(cx))),
                    ),
            )
    }

    /// Controls for the parameters an extension declares.
    fn params(&self, track: Track, index: usize, extension: &'static Extension, cx: &mut Cx) -> Div {
        let values = &self.settings.slots(track)[index].values;
        let rows: Vec<_> = extension
            .params
            .iter()
            .enumerate()
            .map(|(n, param)| {
                let id = format!("param-{}", control_id(track, index, n)).into();
                let value = param.repair(values.get(param.id).copied());
                let set = move |this: &mut Self, value| this.set_value(track, index, param, value);
                param_row(id, param.name, value, param.control, set, cx)
            })
            .collect();
        div().flex().flex_col().gap_2().children(rows)
    }

    fn files_view(&self, extension: &'static Extension, cx: &mut Cx) -> impl IntoElement {
        let quiet = self.muted || self.deafened;
        let hint = if self.voice.as_ref().is_none_or(|v| !v.connected) {
            Some("Зайдите в голосовой канал, чтобы включать звуки")
        } else if !self.settings.is_on(extension.id) {
            Some("Узел выключен в настройках")
        } else if quiet {
            Some("Микрофон выключен: звуки тоже не слышны")
        } else {
            None
        };
        let files: Vec<_> = self
            .files
            .iter()
            .enumerate()
            .map(|(i, file)| {
                let (play, remove) = (file.clone(), file.clone());
                let label = file.rsplit_once('.').map_or(file.as_str(), |(stem, _)| stem).to_owned();
                let sure = self.removing.as_ref() == Some(file);
                let bin = icon_button(("file-remove", i), "trash", if sure { "Точно удалить?" } else { "Удалить" });
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(Button::new(("file", i)).outline().label(label).disabled(hint.is_some()).on_click(
                        cx.listener(move |this, _, _, _| this.backend.send(Command::OpenFile(extension, play.clone()))),
                    ))
                    .child(if sure { bin.danger() } else { bin }.small().on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.remove_file(extension, remove.clone());
                            cx.notify();
                        },
                    )))
            })
            .collect();
        let body = if files.is_empty() {
            empty("Файлов пока нет", format!("Подходят {}", extension.file_types.join(", "))).into_any_element()
        } else {
            div()
                .id("files")
                .size_full()
                .overflow_y_scroll()
                .p_5()
                .flex()
                .flex_wrap()
                .content_start()
                .gap_3()
                .children(files)
                .into_any_element()
        };
        let params = self.settings.extensions.iter().position(|s| s.id == extension.id);
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.header(extension.name, Some(self.close_button(cx))))
            .children(hint.map(|h| div().px_5().pt_3().text_xs().text_color(color::moon()).child(h)))
            .child(div().flex_1().min_h_0().child(body))
            .child(
                div()
                    .flex_none()
                    .p_4()
                    .border_t_1()
                    .border_color(color::line())
                    .flex()
                    .flex_col()
                    .gap_3()
                    .children(params.map(|i| self.params(Track::Microphone, i, extension, cx)))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                Button::new("file-add")
                                    .icon(icon("plus"))
                                    .label("Добавить файлы")
                                    .on_click(cx.listener(move |this, _, _, cx| this.add_files(extension, cx))),
                            )
                            .child(
                                Button::new("sound-stop")
                                    .icon(icon("square"))
                                    .label("Остановить всё")
                                    .disabled(hint.is_some())
                                    .on_click(cx.listener(|this, _, _, _| this.backend.send(Command::StopSounds))),
                            ),
                    ),
            )
    }

    fn device_group(&self, title: &'static str, input: bool, cx: &mut Cx) -> impl IntoElement {
        let (names, current) = if input {
            (&self.devices.0, &self.settings.input_device)
        } else {
            (&self.devices.1, &self.settings.output_device)
        };
        let options = std::iter::once(None).chain(names.iter().cloned().map(Some));
        let rows: Vec<_> = options
            .enumerate()
            .map(|(i, name)| {
                let label = name.clone().unwrap_or_else(|| "Как в системе".into());
                choice((title, i), label, *current == name).on_click(cx.listener(move |this, _, _, cx| {
                    if input {
                        this.settings.input_device = name.clone();
                    } else {
                        this.settings.output_device = name.clone();
                    }
                    this.save_settings();
                    cx.notify();
                }))
            })
            .collect();
        div().flex().flex_col().gap_2().child(section(title)).child(div().flex().flex_wrap().gap_2().children(rows))
    }

    // ---- volumes ----

    fn fader_row(
        &mut self,
        user: UserId,
        heard: Heard,
        symbol: &'static str,
        label: &'static str,
        cx: &mut Cx,
    ) -> impl IntoElement + use<> {
        let silent = self.settings.volume(user, heard) == 0;
        let volume = self.volume(user, heard, cx);
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(icon(symbol).size_3p5().text_color(if silent { color::danger() } else { color::faint() }))
            .child(div().flex_none().w(px(66.0)).text_xs().child(label))
            .child(div().flex_1().min_w_0().child(volume))
    }

    /// How loud something of a participant is, only for us. A click on the number resets it.
    fn volume(&mut self, user: UserId, heard: Heard, cx: &mut Cx) -> impl IntoElement + use<> {
        let volume = self.settings.volume(user, heard);
        let slider = self.fader(user, heard, cx);
        let label = match heard {
            Heard::Voice => "Голос",
            Heard::Sounds => "Саундпад",
            Heard::Screen => "Стрим",
        };
        div()
            .h_7()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div().flex_1().min_w_0().px_2().child(
                    Slider::new(&slider)
                        .bg(color::moon())
                        .text_color(color::text())
                        .accessibility_label(format!("{label}: {}", self.model.name(user))),
                ),
            )
            .child(
                div().w(px(48.0)).flex_none().flex().justify_end().child(
                    Button::new(("fader-reset", user.0 as usize * 3 + heard as usize))
                        .ghost()
                        .xsmall()
                        .label(format!("{volume} %"))
                        .tooltip("Вернуть 100 %")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_volume(user, heard, Volumes::NORMAL);
                            cx.notify();
                        })),
                ),
            )
    }
}

/// Messages and their field, in the middle when there is more room than they need.
fn column() -> Div {
    div().w_full().max_w(px(READABLE)).mx_auto()
}

fn channel_group(channel: ChannelId) -> SharedString {
    format!("channel-{channel}").into()
}

/// Cut to its place, whole in the tooltip.
fn full_name(id: impl Into<gpui::ElementId>, name: String) -> impl IntoElement {
    let whole = name.clone();
    div().id(id).truncate().tooltip(move |window, cx| Tooltip::new(whole.clone()).build(window, cx)).child(name)
}

/// Tells the plugin what was clicked in its panel.
fn panel_click(id: String) -> impl Fn(&mut AppView, &gpui::ClickEvent, &mut Window, &mut Cx) + 'static {
    move |this, _, _, _| {
        if let Some(picker) = &this.picker {
            picker.panel.input(id.clone(), PanelInput::Click);
        }
    }
}

/// A switch or a number, with its name.
fn param_row(
    id: SharedString,
    name: impl Into<SharedString>,
    value: f32,
    control: Control,
    set: impl Fn(&mut AppView, f32) + Clone + 'static,
    cx: &mut Cx,
) -> Div {
    let control = match control {
        Control::Switch => Switch::new(id)
            .small()
            .checked(value != 0.0)
            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                set(this, f32::from(*on));
                cx.notify();
            }))
            .into_any_element(),
        Control::Range { min, max, step, unit } => {
            let button = |name, label, to: f32, usable| {
                let set = set.clone();
                let id = SharedString::from(format!("{id}-{name}"));
                Button::new(id).xsmall().outline().label(label).disabled(!usable).on_click(cx.listener(
                    move |this, _, _, cx| {
                        set(this, to.clamp(min, max));
                        cx.notify();
                    },
                ))
            };
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(button("less", "−", value - step, value > min))
                .child(div().w(px(56.0)).text_center().child(format!("{value:.0} {unit}")))
                .child(button("more", "+", value + step, value < max))
                .into_any_element()
        }
    };
    div().flex_none().flex().items_center().justify_between().text_xs().child(name.into()).child(control)
}

/// Tells the same control of different tracks, nodes and parameters apart.
fn control_id(track: Track, node: usize, param: usize) -> usize {
    (track as usize * 1000 + node) * 100 + param
}

fn choice(id: impl Into<gpui::ElementId>, label: impl Into<SharedString>, selected: bool) -> Button {
    let button = Button::new(id).small().label(label);
    if selected { button.primary() } else { button.outline() }
}

/// "14:05" today, "3.02 14:05" earlier.
fn clock(ms: i64) -> String {
    let Some(time) = DateTime::from_timestamp_millis(ms).map(|t| t.with_timezone(&Local)) else {
        return String::new();
    };
    let format = if time.date_naive() == Local::now().date_naive() { "%H:%M" } else { "%-d.%m %H:%M" };
    time.format(format).to_string()
}
