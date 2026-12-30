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
use sleep_media_audio::{Extension, Track};
use sleep_plugin::ui::{self, Region};
use sleep_protocol::*;
use sleep_ui::{avatar, color, empty, icon, icon_button, person, section};

use super::plugin_ui::Owner;
use super::{AppView, Ask, Center, Deleting, Stage, TYPING_SHOWN, Tab};
use crate::backend::Command;
use crate::settings::{Heard, Volumes};

type Cx<'a> = Context<'a, AppView>;

const TRUST: &str = "Плагин получит доступ ко всему: файлам, аккаунту, разговорам. \
                     Включайте, только если доверяете автору";

/// Messages of one author closer than this share a header.
const GROUP_MS: i64 = 5 * 60 * 1000;

const STRIP_HEIGHT: f32 = 44.0;
/// The list of topics and rooms.
const LIST_WIDTH: f32 = 236.0;

/// Lines longer than this are hard to read.
const READABLE: f32 = 860.0;

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Cx) -> impl IntoElement {
        self.name_topic(window, cx);
        self.prepare_plugins(window, cx);
        // Without a focus nobody hears the keys.
        if window.focused(cx).is_none() {
            self.focus.focus(window, cx);
        }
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
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && this.stage == Stage::Main && this.escape() {
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .child(content)
            .when(self.stage == Stage::Main, |d| d.children(self.above_window(cx)))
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
                        .on_click(act(cx, |this, _| {
                            this.registering = !this.registering;
                            this.sign_in_error = None;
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
                        .child(
                            Button::new("plugin-no")
                                .outline()
                                .label("Отмена")
                                .on_click(act(cx, |this, _| drop(this.offers.pop_front()))),
                        )
                        .child(
                            Button::new("plugin-yes")
                                .primary()
                                .label(yes)
                                .on_click(act(cx, |this, cx| this.accept_plugin(cx))),
                        ),
                )
        } else if self.restarting {
            let about = if self.voice.is_some() {
                "Новая версия плагина заработает после перезапуска. Вы выйдете из голосового канала"
            } else {
                "Новая версия плагина заработает после перезапуска"
            };
            card.child(title("Перезапустить Sleep?".into())).child(muted(about.into())).child(
                buttons
                    .child(Button::new("restart-later").outline().label("Позже").on_click(act(cx, |this, _| {
                        this.restarting = false;
                    })))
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

    // ---- the window ----

    /// The list, what we watch or have opened, and the messages: everything has a place of
    /// its own, whatever else is open.
    fn main_view(&mut self, width: gpui::Pixels, cx: &mut Cx) -> Div {
        let wide = width > px(1080.0);
        let menu = self.participant_menu(cx).map(|menu| {
            // Over the list: a native video layer would cover it anywhere else.
            menu.absolute().left(px(6.0)).bottom(px(STRIP_HEIGHT + 6.0))
        });
        let stage = match (self.center, self.watching) {
            (Center::Settings, _) => Some(self.settings_view(cx).into_any_element()),
            (Center::People, _) => Some(self.members_view(cx).into_any_element()),
            (Center::Page(plugin), _) => Some(self.page_view(plugin, cx)),
            (Center::Content, Some(user)) => Some(self.screen_view(user, wide, cx).into_any_element()),
            (Center::Content, None) => None,
        };
        let beside = stage.is_some();
        let chat = (!self.panel_hidden()).then(|| {
            let place = div().h_full().min_w_0();
            let place = if beside {
                let width = if wide { 320.0 } else { 300.0 };
                place.flex_none().w(px(width)).border_l_1().border_color(color::line())
            } else {
                place.flex_1()
            };
            place.child(self.chat_view(cx))
        });
        let middle = div()
            .size_full()
            .flex()
            .child(self.channels(cx))
            .children(stage.map(|stage| div().flex_1().min_w_0().h_full().child(stage)))
            .children(chat);
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .child(self.top_bar(cx))
            .when(!self.online, |d| {
                d.child(div().px_4().py_1().text_xs().text_color(color::moon()).child("Нет связи, переподключаюсь…"))
            })
            .child(div().flex_1().min_h_0().child(middle))
            // In the flow, not above it: nothing can cover a screen that a plugin draws.
            .children(
                self.notice.clone().map(|text| {
                    div().flex_none().mx_4().my_2().px_4().py_2().rounded_lg().bg(color::raised()).child(text)
                }),
            )
            .child(self.strip(cx))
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
        let [before, after] = self.around(&Region::TopBar, cx);
        let (people, settings) = (self.center == Center::People, self.center == Center::Settings);
        div()
            .relative()
            .flex_none()
            // The system draws the window's buttons here on macOS.
            .pl(px(if cfg!(target_os = "macos") { 88.0 } else { 16.0 }))
            .pr_3()
            .bg(color::panel())
            .border_b_1()
            .border_color(color::line())
            .flex()
            .items_center()
            .children(before)
            .child(
                handle("server")
                    .flex_1()
                    .min_w(px(24.0))
                    .pr_5()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_color(color::muted())
                    .child(icon("moon").size_4().flex_none().text_color(color::moon()))
                    .child(div().min_w_0().truncate().child(host)),
            )
            .child(
                div()
                    .h(px(48.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(self.watching.is_some() && self.center == Center::Content, |d| {
                        d.child(
                            toggle("toggle-chat", "Чат", !self.chat_hidden)
                                .tooltip(if self.chat_hidden {
                                    "Показать чат"
                                } else {
                                    "Скрыть чат"
                                })
                                .on_click(act(cx, |this, _| {
                                    this.chat_hidden = !this.chat_hidden;
                                    this.open_history();
                                })),
                        )
                    })
                    .child(toggle("everybody", "Участники", people).icon(icon("users")).on_click(act(
                        cx,
                        move |this, _| {
                            this.center = if people { Center::Content } else { Center::People };
                        },
                    )))
                    .child(toggle("settings", "Настройки", settings).icon(icon("settings")).on_click(act(
                        cx,
                        move |this, _| {
                            if settings {
                                this.center = Center::Content;
                            } else {
                                this.open_settings();
                            }
                        },
                    ))),
            )
            .children(after)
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
            .flex_wrap()
            .items_center()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_w(px(170.0))
                    .child(div().text_xs().text_color(color::muted()).child("Приглашение на одного человека"))
                    .child(div().text_color(color::moon()).child(code)),
            )
            .child(Button::new("copy-invite").small().label("Скопировать и закрыть").on_click(act(
                cx,
                move |this, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                    this.invite = None;
                },
            )))
    }

    /// A screen, and below it what belongs to it: nothing can lie over the picture.
    fn screen_view(&mut self, user: UserId, wide: bool, cx: &mut Cx) -> impl IntoElement + use<> {
        let title = match &self.picture {
            Some((width, height)) if wide => format!("{} · {width}×{height}", self.model.name(user)),
            _ => self.model.name(user).to_owned(),
        };
        let volume = self.volume(user, Heard::Screen, cx).into_any_element();
        let picture = self
            .image
            .clone()
            .map(|i| gpui::img(i).object_fit(gpui::ObjectFit::Contain).size_full().into_any_element());
        let [before, after] = self.around(&Region::Screen, cx);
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
                    .when(self.picture.is_none() && !self.watch_paused, |d| {
                        d.child(div().absolute().inset_0().child(empty("", "Ждём картинку…")))
                    }),
            )
            // Below the picture: a native video layer would cover it.
            .when(self.watch_paused, |d| {
                d.child(
                    div()
                        .flex_none()
                        .px_4()
                        .py_2()
                        .bg(color::panel())
                        .text_sm()
                        .text_color(color::moon())
                        .child("Картинка на паузе: не хватает скорости интернета. Звук идёт, картинка вернётся сама"),
                )
            })
            .child(
                div()
                    .relative()
                    .h(px(40.0))
                    .flex_none()
                    .px_4()
                    .flex()
                    .items_center()
                    .gap_2()
                    .children(before)
                    .child(icon("monitor-up").size_4().flex_none().text_color(color::moon()))
                    .child(div().flex_1().min_w(px(40.0)).child(full_name("screen-name", title)))
                    .child(icon("volume-2").size_3p5().flex_none().text_color(color::faint()))
                    .when(wide, |d| {
                        d.child(div().flex_none().text_xs().text_color(color::muted()).child("Звук стрима"))
                    })
                    .child(div().w(px(if wide { 150.0 } else { 120.0 })).flex_none().child(volume))
                    .child(
                        icon_button("stop-watching", "x", "Закрыть экран")
                            .small()
                            .label(if wide { "Закрыть экран" } else { "Закрыть" })
                            .on_click(act(cx, |this, cx| this.stop_watching(cx))),
                    )
                    .children(after),
            )
    }

    /// Everybody on the server.
    fn members_view(&self, cx: &mut Cx) -> impl IntoElement {
        let actions = div()
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .when(self.model.my_role().can_invite(), |d| {
                d.child(
                    Button::new("invite")
                        .small()
                        .outline()
                        .icon(icon("user-plus"))
                        .label("Пригласить")
                        .disabled(self.invite.is_some())
                        .on_click(act(cx, |this, _| this.backend.send(Command::CreateInvite))),
                )
            })
            .child(self.close_button(cx));
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.header("Участники", Some(actions.into_any_element())))
            .children(self.invite.clone().map(|code| self.invite_card(code, cx)))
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
                    .children(self.members(true, cx))
                    .children(self.members(false, cx)),
            )
    }

    fn members(&self, online: bool, cx: &mut Cx) -> Option<Div> {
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
            let [before, after] = self.around(&Region::Person(u.id.0), cx);
            div()
                .relative()
                .max_w_full()
                .flex()
                .items_center()
                .gap_3()
                .when(!online, |d| d.opacity(0.45))
                .children(before)
                .child(avatar(&u.display_name, u.id.0, 28.0, false))
                .child(div().min_w_0().child(full_name(("member", u.id.0 as usize), name)))
                .children(room.map(|r| div().min_w_0().truncate().text_xs().text_color(color::moon()).child(r)))
                .children(role.map(|r| div().flex_none().text_xs().text_color(color::faint()).child(r)))
                .children(after)
        };
        let members = self.model.members().into_iter();
        let people: Vec<_> = members.filter(|u| self.model.online.contains(&u.id) == online).map(person).collect();
        (!people.is_empty()).then(|| {
            let title =
                section(if online { "В сети" } else { "Не в сети" }).flex().child(format!(" · {}", people.len()));
            div().flex().flex_col().gap_2().child(title).children(people)
        })
    }

    // ---- below: the call ----

    /// Keep the call controls below both the chat and the native video surface.
    fn strip(&self, cx: &mut Cx) -> impl IntoElement {
        let room = self.voice.as_ref().map(|v| {
            let name = self.model.channel(v.channel).map(|c| c.name.clone()).unwrap_or_default();
            if v.connected {
                (name, color::voice())
            } else {
                (format!("Подключение… {name}"), color::moon())
            }
        });
        let (room, tone) = room.unwrap_or_else(|| ("Вы не в комнате".into(), color::muted()));
        let [before, after] = self.around(&Region::Strip, cx);
        div()
            .relative()
            .flex_none()
            .h(px(STRIP_HEIGHT))
            .px_3()
            .bg(color::panel())
            .border_t_1()
            .border_color(color::line())
            .flex()
            .items_center()
            .gap_3()
            .children(before)
            .child(div().flex_none().flex().gap_1().child(self.sound_switches(cx)).child(self.room_switches(cx)))
            .child(div().flex_none().w(px(1.0)).h_5().bg(color::line()))
            .child(div().flex_1().min_w_0().text_color(tone).child(full_name("shown-room", room)))
            .when(self.voice.is_some(), |d| {
                d.child(
                    icon_button("leave", "phone-off", "Выйти из комнаты")
                        .label("Выйти из комнаты")
                        .danger()
                        .on_click(act(cx, |this, _| this.leave_voice())),
                )
            })
            .children(after)
    }

    // ---- the list: topics, rooms and the people in them ----

    /// Always there. Each half scrolls on its own, so that many topics never push the rooms
    /// out of sight.
    fn channels(&self, cx: &mut Cx) -> impl IntoElement {
        let rooms: Vec<_> = self.model.channels.iter().filter(|c| c.kind == ChannelKind::Voice).cloned().collect();
        let half = || div().min_w_0().flex().flex_col().gap_1();
        let [before, after] = self.around(&Region::Channels, cx);
        div()
            .relative()
            .flex_none()
            .w(px(LIST_WIDTH))
            .h_full()
            .bg(color::panel())
            .border_r_1()
            .border_color(color::line())
            .flex()
            .flex_col()
            .p_2()
            .gap_1()
            .children(before)
            .child(
                half()
                    .flex_1()
                    .min_h(px(90.0))
                    .child(self.list_heading(ChannelKind::Text, "Темы", "Создать тему", cx))
                    .children(self.name_field(ChannelKind::Text))
                    .child(self.topics(cx)),
            )
            .child(div().flex_none().h(px(1.0)).bg(color::line()))
            .child(
                half()
                    .min_h_0()
                    .max_h(gpui::relative(0.6))
                    .child(self.list_heading(ChannelKind::Voice, "Комнаты", "Создать комнату", cx))
                    .children(self.name_field(ChannelKind::Voice))
                    .child(self.voice_list(rooms, cx)),
            )
            .children(after)
    }

    fn list_heading(&self, kind: ChannelKind, title: &'static str, create: &'static str, cx: &mut Cx) -> Div {
        let open = self.creating == Some(kind);
        section(title).flex_none().h_6().flex().items_center().justify_between().pl_2().when(
            self.model.my_role().can_manage_channels(),
            |d| {
                let (symbol, tooltip) = if open { ("x", "Не создавать") } else { ("plus", create) };
                d.child(icon_button(create, symbol, tooltip).xsmall().on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.toggle_creating(kind, window, cx);
                    },
                )))
            },
        )
    }

    fn name_field(&self, kind: ChannelKind) -> Option<Div> {
        (self.creating == Some(kind)).then(|| div().flex_none().child(Input::new(&self.fields.channel).small()))
    }

    fn voice_list(&self, rooms: Vec<Channel>, cx: &mut Cx) -> AnyElement {
        const ROOM: f32 = 30.0;
        const MEMBER: f32 = 25.0;
        const MOVE: f32 = 50.0;
        let height = ROOM * rooms.len() as f32
            + MEMBER * self.model.voice.len() as f32
            + if self.moving.is_some() { MOVE } else { 0.0 };
        // Nobody knows how high things of plugins are; only the scrollbar wants to.
        let known = rooms.iter().all(|r| !self.has_parts(&Region::Room(r.id.0)));
        let list = div().id("rooms").min_h_0().when(known, |d| d.h(px(height))).flex().flex_col().children(
            rooms.into_iter().map(|c| {
                let id = c.id;
                let mine = self.in_room(id);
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
                    .text_color(if mine { color::voice() } else { color::muted() })
                    // In our own room there is nothing to click for.
                    .when(!mine, |d| {
                        d.cursor_pointer()
                            .hover(|s| s.bg(color::raised()).text_color(color::text()))
                            .on_click(act(cx, move |this, _| this.join_voice(id, None)))
                    })
                    .child(icon("volume-2").size_4().flex_none())
                    .child(div().flex_1().min_w_0().child(full_name(("voice-name", id.0 as usize), c.name.clone())))
                    .when(count > 0, |d| d.child(div().text_xs().text_color(color::voice()).child(count.to_string())))
                    .children(self.channel_bin(&c, cx));
                let moving = self.moving.filter(|(to, _)| *to == id).map(|(_, watch)| {
                    div()
                        .flex_none()
                        .h(px(MOVE))
                        .pl_8()
                        .text_xs()
                        .text_color(color::danger())
                        .child("Ваш показ остановится")
                        .on_mouse_down_out(act(cx, |this, _| this.moving = None))
                        .child(
                            div()
                                .flex()
                                .gap_1()
                                .child(
                                    Button::new("move-yes")
                                        .xsmall()
                                        .danger()
                                        .label("Перейти")
                                        .on_click(act(cx, move |this, _| this.move_to(id, watch))),
                                )
                                .child(
                                    Button::new("move-no")
                                        .xsmall()
                                        .outline()
                                        .label("Остаться")
                                        .on_click(act(cx, |this, _| this.moving = None)),
                                ),
                        )
                });
                let [before, after] = self.around(&Region::Room(id.0), cx);
                let room =
                    div().relative().flex_none().flex().flex_col().children(before).child(header).children(moving);
                let people: Vec<_> = people.into_iter().map(|p| self.participant(p, mine, MEMBER, cx)).collect();
                room.children(people).children(after)
            }),
        );
        if known { list.overflow_y_scrollbar().into_any_element() } else { list.overflow_y_scroll().into_any_element() }
    }

    /// Somebody in a room.
    fn participant(&self, p: VoiceState, mine: bool, height: f32, cx: &mut Cx) -> AnyElement {
        let user = p.user_id;
        let me = Some(user) == self.model.me;
        let name = self.model.name(user).to_owned();
        let speaking = self.model.speaking.contains(&user);
        let [before, after] = self.around(&Region::Person(user.0), cx);
        // Only those we hear have something to set.
        let menu = mine && self.has_menu(p);
        let tooltip = match (menu, p.sharing) {
            (true, _) => format!("{name} · Громкость"),
            (false, true) => format!("{name} · Показывает экран"),
            (false, false) => name.clone(),
        };
        div()
            .relative()
            .id(("person", user.0 as usize))
            .h(px(height))
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .pl_6()
            .pr_2()
            .rounded_md()
            .text_xs()
            .text_color(if speaking { color::voice() } else { color::text() })
            .children(before)
            .child(
                div()
                    .id(("person-name", user.0 as usize))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(avatar(&name, user.0, 20.0, speaking))
                    .child(div().min_w_0().truncate().child(if me { format!("{name} (вы)") } else { name }))
                    // It would cover the menu.
                    .when(self.tuned.is_none(), |d| {
                        d.tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                    }),
            )
            .when(p.muted || p.deafened, |d| {
                let symbol = if p.deafened { "headphone-off" } else { "mic-off" };
                d.child(icon(symbol).size_3p5().text_color(color::danger()))
            })
            .when(p.sharing && me, |d| d.child(icon("monitor-up").size_3p5().text_color(color::moon())))
            .when(p.sharing && !me, |d| d.child(self.screen_button(user, mine, cx)))
            .children(after)
            .when(menu, |d| {
                let open = act(cx, move |this, _| this.tuned = Some(user));
                let open = std::rc::Rc::new(open);
                let left = open.clone();
                d.cursor_pointer()
                    .when(self.tuned == Some(user), |d| d.bg(color::raised()))
                    .hover(|s| s.bg(color::raised()))
                    .on_mouse_down(MouseButton::Right, move |e, window, cx| open(e, window, cx))
                    .on_mouse_down(MouseButton::Left, move |e, window, cx| left(e, window, cx))
            })
            .into_any_element()
    }

    /// Shows that somebody shares their screen, and opens it.
    fn screen_button(&self, user: UserId, mine: bool, cx: &mut Cx) -> impl IntoElement + use<> {
        let watching = self.watching == Some(user);
        let closes = watching && self.center == Center::Content;
        let coming = self.to_watch == Some(user);
        let tooltip = match (watching, closes, coming, mine) {
            (true, true, ..) => "Закрыть экран",
            (true, false, ..) => "Вернуться к экрану",
            (_, _, true, _) => "Подключаюсь…",
            (_, _, _, true) => "Смотреть экран",
            (_, _, _, false) => "Войти в комнату и смотреть экран",
        };
        let tone = if watching { color::voice() } else { color::moon() };
        let button = icon_button(("watch", user.0 as usize), "monitor-up", tooltip)
            .xsmall()
            .outline()
            .text_color(tone)
            .when(watching, |b| b.border_color(tone))
            .selected(watching)
            .disabled(coming)
            .on_click(cx.listener(move |this, _, window, cx| {
                if closes {
                    this.stop_watching(cx);
                } else if watching {
                    this.center = Center::Content;
                } else {
                    this.watch(user, window, cx);
                }
                cx.notify();
            }));
        // The row itself opens the menu.
        div().flex_none().on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()).child(button)
    }

    fn has_menu(&self, p: VoiceState) -> bool {
        !self.heard(p).is_empty() || self.has_parts(&Region::PersonMenu(p.user_id.0))
    }

    /// What of somebody can be made louder or quieter. Of our own sounds, we hear the clips.
    fn heard(&self, p: VoiceState) -> Vec<(Heard, &'static str, &'static str)> {
        let mine = Some(p.user_id) == self.model.me;
        [
            (Heard::Voice, "volume-2", "Голос", !mine),
            (Heard::Sounds, "music", "Саундпад", !mine || self.settings.plays_sounds()),
            (Heard::Screen, "monitor-up", "Стрим", !mine && p.sharing),
        ]
        .into_iter()
        .filter(|(.., shown)| *shown)
        .map(|(heard, symbol, label, _)| (heard, symbol, label))
        .collect()
    }

    fn participant_menu(&mut self, cx: &mut Cx) -> Option<Div> {
        let state = *self.model.voice.get(&self.tuned?).filter(|v| self.in_room(v.channel_id))?;
        let user = state.user_id;
        let me = Some(user) == self.model.me;
        let name = self.model.name(user).to_owned();
        let [before, after] = self.around(&Region::PersonMenu(user.0), cx);
        let mut menu = div()
            .relative()
            .w(px(LIST_WIDTH - 12.0))
            .occlude()
            .bg(color::panel())
            .border_1()
            .border_color(color::line())
            .shadow_lg()
            .rounded_lg()
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .on_mouse_down_out(act(cx, |this, _| {
                this.tuned = None;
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
                    .child(icon_button("tuned-close", "x", "Закрыть").small().on_click(act(cx, |this, _| {
                        this.tuned = None;
                    }))),
            )
            .children(before);
        let tracks = self.heard(state);
        if !tracks.is_empty() {
            menu = menu.child(section("Громкость у вас"));
            for (heard, symbol, label) in tracks {
                menu = menu.child(self.fader_row(user, heard, symbol, label, cx));
            }
        }
        Some(menu.children(after))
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
        .on_click(act(cx, |this, _| this.toggle_muted()));
        let deafen = icon_button(
            "deafen",
            if self.deafened { "headphone-off" } else { "headphones" },
            if self.deafened { "Включить звук" } else { "Выключить звук" },
        )
        .map(|b| if self.deafened { b.danger() } else { b.outline() })
        .on_click(act(cx, |this, _| this.toggle_deafened()));
        div().flex_none().flex().gap_1().child(mute).child(deafen)
    }

    fn room_switches(&self, cx: &mut Cx) -> impl IntoElement {
        let row = div().flex_none().flex().items_center().gap_1();
        if self.voice.is_none() {
            return row;
        }
        let [before, after] = self.around(&Region::Switches, cx);
        row.relative().children(before).children(after)
    }

    /// The first click asks in words, the second one deletes. Anything else takes it back.
    fn bin(
        &self,
        what: Deleting,
        tooltip: &'static str,
        question: &'static str,
        group: SharedString,
        cx: &mut Cx,
    ) -> Div {
        let id = match what {
            Deleting::Channel(id) => ("delete-channel", id.0 as usize),
            Deleting::Message(id) => ("delete-message", id.0 as usize),
        };
        let click = cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
            cx.stop_propagation();
            this.delete(what, event.click_count());
            cx.notify();
        });
        let place = div().flex_none();
        if self.deleting == Some(what) {
            return place
                .on_mouse_down_out(act(cx, |this, _| this.deleting = None))
                .child(Button::new(id).xsmall().danger().label(question).on_click(click));
        }
        let button = icon_button(id, "trash", tooltip).xsmall().on_click(click);
        place.invisible().group_hover(group, |s| s.visible()).child(button)
    }

    fn channel_bin(&self, channel: &Channel, cx: &mut Cx) -> Option<Div> {
        let id = channel.id;
        let (tooltip, question) = match channel.kind {
            ChannelKind::Text => ("Удалить тему", "Удалить?"),
            ChannelKind::Voice if self.in_room(id) => ("Удалить комнату", "Удалить и выйти?"),
            ChannelKind::Voice => ("Удалить комнату", "Удалить?"),
        };
        self.model
            .my_role()
            .can_manage_channels()
            .then(|| self.bin(Deleting::Channel(id), tooltip, question, channel_group(id), cx))
    }

    pub fn header(&self, title: impl Into<SharedString>, close: Option<AnyElement>) -> impl IntoElement {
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

    pub fn close_button(&self, cx: &mut Cx) -> AnyElement {
        Button::new("close")
            .small()
            .outline()
            .icon(icon("x"))
            .label("Закрыть")
            .on_click(act(cx, |this, _| {
                this.center = Center::Content;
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
            let [before, after] = self.around(&Region::Topic(id.0), cx);
            div()
                .relative()
                .id(("topic", id.0 as usize))
                .group(channel_group(id))
                .flex_none()
                .h(px(30.0))
                .w_full()
                .flex()
                .items_center()
                .gap_1p5()
                .cursor_pointer()
                .text_color(match self.selected == Some(id) {
                    true => color::moon(),
                    false if unread => color::text(),
                    false => color::muted(),
                })
                .when(self.selected == Some(id), |d| d.bg(color::raised()))
                .hover(|s| s.text_color(color::text()).bg(color::raised()))
                .tooltip(move |window, cx| Tooltip::new(name.clone()).build(window, cx))
                .rounded_md()
                .px_2()
                .children(before)
                .child(icon("hash").size_4().flex_none())
                .child(div().min_w_0().flex_1().truncate().child(c.name.clone()))
                .when(unread, |d| d.child(div().size(px(7.0)).flex_none().rounded_full().bg(color::moon())))
                .when(draft, |d| d.child(div().text_xs().text_color(color::moon()).child("Черновик")))
                .children(self.channel_bin(c, cx))
                .children(after)
                .on_click(cx.listener(move |this, _, window, cx| this.select(id, window, cx)))
        });
        let topics: Vec<_> = topics.collect();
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
        let [before, after] = self.around(&Region::Chat, cx);
        let [before_field, after_field] = self.around(&Region::Field, cx);
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(40.0))
                    .flex_none()
                    .px_4()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_color(color::moon())
                    .child(icon("hash").size_4().flex_none())
                    .child(
                        div()
                            .min_w_0()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(full_name("current-topic", channel.name.clone())),
                    ),
            )
            .children(before)
            .child(div().flex_1().min_h_0().pb_2().child(messages))
            .child(
                column()
                    .relative()
                    .px_4()
                    .pt_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .children(before_field)
                    .child(div().flex_1().child(Input::new(&self.fields.message)))
                    .child(
                        Button::new("send")
                            .primary()
                            .icon(icon("arrow-up"))
                            .tooltip("Отправить")
                            .accessibility_label("Отправить")
                            .on_click(cx.listener(|this, _, window, cx| this.send_message(window, cx))),
                    )
                    .children(after_field),
            )
            .child(column().h_6().px_4().text_xs().text_color(color::muted()).child(typing))
            .children(after)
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
        let [before, after] = self.around(&Region::Message(id.0), cx);
        let body = div()
            .flex_1()
            .min_w_0()
            .children(before)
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
            .when(m.edited_at.is_some(), |d| d.child(div().text_xs().text_color(color::faint()).child("изменено")))
            .children(after);
        let row = column()
            .relative()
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
            .children(deletable.then(|| self.bin(Deleting::Message(id), "Удалить сообщение", "Удалить?", group, cx)));
        // Centred here, so that the margins scroll as well.
        div().w_full().flex().child(row).into_any_element()
    }

    fn settings_view(&self, cx: &mut Cx) -> impl IntoElement {
        let [before, after] = self.around(&Region::Settings, cx);
        let tabs = [(Tab::Sound, "Звук"), (Tab::Plugins, "Плагины"), (Tab::Account, "Аккаунт")];
        let tabs = tabs.map(|(tab, label)| {
            toggle(label, label, self.tab == tab).on_click(act(cx, move |this, _| {
                this.tab = tab;
                this.asking = None;
            }))
        });
        let body = div()
            .relative()
            // Every tab scrolls on its own.
            .id(("settings-body", self.tab as usize))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_5()
            .flex()
            .flex_col()
            .gap_6()
            .children(before);
        let body = match self.tab {
            Tab::Sound => body
                .child(self.device_group("Микрофон", true, cx))
                .child(self.device_group("Динамики", false, cx))
                .child(self.pipeline_group(Track::Microphone, cx))
                .child(self.pipeline_group(Track::Voices, cx)),
            Tab::Plugins => body.child(self.plugins_group(cx)),
            Tab::Account => body.child(self.account_group(cx)),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.header("Настройки", Some(self.close_button(cx))))
            .child(div().flex_none().px_5().flex().gap_2().children(tabs))
            .child(body.children(after))
    }

    fn account_group(&self, cx: &mut Cx) -> impl IntoElement {
        let name = self.model.me.map(|me| self.model.name(me).to_owned()).unwrap_or_default();
        div()
            .flex()
            .flex_col()
            .items_start()
            .gap_3()
            .child(
                div().child(name).child(div().text_xs().text_color(color::muted()).child(self.settings.server.clone())),
            )
            .child(
                Button::new("sign-out")
                    .outline()
                    .icon(icon("log-out"))
                    .label("Выйти из аккаунта")
                    .on_click(cx.listener(|this, _, _, _| this.backend.send(Command::SignOut))),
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
                let [before, after] =
                    if on { self.around(&Region::Node(track, extension.id.into()), cx) } else { [vec![], vec![]] };
                let arrow = |id, name, tooltip, row: Option<usize>| {
                    let to = row.and_then(|r| shown.get(r)).map(|(i, _)| *i);
                    icon_button((id, control_id(track, i)), name, tooltip).small().disabled(to.is_none()).on_click(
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
                    .relative()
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
                            .child(Switch::new(("extension", control_id(track, i))).checked(on).on_click(cx.listener(
                                move |this, on: &bool, _, cx| {
                                    this.switch_extension(track, i, *on);
                                    cx.notify();
                                },
                            )))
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
                    .children(before)
                    .children((on && !extension.params.is_empty()).then(|| self.params(track, i, extension, cx)))
                    .children(after)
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
                let asking = self.asking.as_ref().filter(|(asked, _)| asked == name).map(|(_, ask)| *ask);
                let (about, tone) = match asking {
                    Some(Ask::Allow) => (TRUST, color::moon()),
                    Some(Ask::Remove) => ("Удалить плагин? Его настройки и сохранённые файлы останутся", color::moon()),
                    None if self.updated.contains(name) => ("Новая версия заработает после перезапуска", color::moon()),
                    None if allowed => ("Работает с полным доступом к компьютеру", color::muted()),
                    None => ("Не запущен", color::muted()),
                };
                let description = (!plugin.about.is_empty())
                    .then(|| div().text_xs().text_color(color::muted()).child(plugin.about.clone()));
                let danger = |button: Button, sure| if sure { button.danger() } else { button.outline() };
                let target = name.clone();
                let button = Button::new(("plugin", i)).small();
                let button = if allowed {
                    button
                        .outline()
                        .label("Выключить")
                        .on_click(act(cx, move |this, cx| this.forbid_plugin(&target, cx)))
                } else {
                    let sure = asking == Some(Ask::Allow);
                    danger(button, sure)
                        .label(if sure { "Доверяю, включить" } else { "Включить" })
                        .on_click(act(cx, move |this, cx| this.allow_plugin(target.clone(), cx)))
                };
                let target = name.clone();
                let sure = asking == Some(Ask::Remove);
                let remove = danger(Button::new(("plugin-remove", i)).small(), sure)
                    .label(if sure { "Точно удалить" } else { "Удалить" })
                    .on_click(act(cx, move |this, cx| this.remove_plugin(&target, cx)));
                div()
                    .flex()
                    // The buttons go below the text when there is little room.
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(color::raised())
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(220.0))
                            .child(plugin.title.clone())
                            .children(description)
                            .child(div().text_xs().text_color(tone).child(about)),
                    )
                    .child(button)
                    .child(remove)
            })
            .collect();
        let hint = "Чтобы установить или обновить плагин, перетащите его файл .sleepplugin в окно Sleep";
        let restart = (!self.updated.is_empty()).then(|| {
            Button::new("plugins-restart").small().primary().label("Перезапустить Sleep").on_click(act(
                cx,
                |this, _| {
                    this.restarting = true;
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
                    .flex_wrap()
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
    fn params(&self, track: Track, index: usize, extension: &'static Extension, cx: &mut Cx) -> AnyElement {
        let values = extension.values(&self.settings.slots(track)[index].values);
        let view = ui::column(extension.params.iter().zip(values).map(|(p, value)| ui::param(p, value)));
        self.draw(Owner::Node(track, index), &format!("params-{}", control_id(track, index)), &view, true, cx)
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
                choice((title, i), label, *current == name).on_click(act(cx, move |this, _| {
                    if input {
                        this.settings.input_device = name.clone();
                    } else {
                        this.settings.output_device = name.clone();
                    }
                    this.save_settings();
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
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(icon(symbol).size_3p5().text_color(if silent { color::danger() } else { color::faint() }))
                    .child(div().text_xs().child(label)),
            )
            .child(volume)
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
                        .on_click(act(cx, move |this, _| this.set_volume(user, heard, Volumes::NORMAL))),
                ),
            )
    }
}

/// Handles a click or the like, and has the window drawn anew.
fn act<E: 'static, F: Fn(&mut AppView, &mut Cx) + 'static>(
    cx: &Cx,
    act: F,
) -> impl Fn(&E, &mut Window, &mut gpui::App) + use<E, F> {
    let view = cx.weak_entity();
    move |_, _, cx| {
        let _ = view.update(cx, |this, cx| {
            act(this, cx);
            cx.notify();
        });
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

/// Tells the same control of different tracks and nodes apart.
fn control_id(track: Track, node: usize) -> usize {
    track as usize * 1000 + node
}

fn choice(id: impl Into<gpui::ElementId>, label: impl Into<SharedString>, selected: bool) -> Button {
    let button = Button::new(id).small().label(label);
    if selected { button.primary() } else { button.outline() }
}

/// A button of something that is open or not: it shows which, and changes it.
fn toggle(id: impl Into<gpui::ElementId>, label: &'static str, open: bool) -> Button {
    opens(Button::new(id).small().outline().label(label), open)
}

/// The look of a button while what it opens is open.
pub fn opens(button: Button, open: bool) -> Button {
    button.selected(open).when(open, |b| b.outline().border_color(color::moon()).text_color(color::moon()))
}

/// "14:05" today, "3.02 14:05" earlier.
fn clock(ms: i64) -> String {
    let Some(time) = DateTime::from_timestamp_millis(ms).map(|t| t.with_timezone(&Local)) else {
        return String::new();
    };
    let format = if time.date_naive() == Local::now().date_naive() { "%H:%M" } else { "%-d.%m %H:%M" };
    time.format(format).to_string()
}
