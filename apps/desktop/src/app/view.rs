//! Layout only: every handler calls a method of [`AppView`].

use chrono::{DateTime, Local};
use gpui::prelude::*;
use gpui::{
    AnyElement, ClipboardItem, Context, Div, ExternalPaths, FontWeight, SharedString, Stateful, Window, div, list, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::Input;
use gpui_component::slider::Slider;
use gpui_component::switch::Switch;
use gpui_component::{Disableable, Sizable};
use sleep_media_audio::{Control, Extension, Track};
use sleep_media_video::Listen;
use sleep_protocol::*;
use sleep_ui::{avatar, color, empty, icon, icon_button, section};

use super::{AppView, Center, Stage, TYPING_SHOWN};
use crate::backend::Command;
use crate::settings::{Heard, Quality, Volumes};

type Cx<'a> = Context<'a, AppView>;

const TRUST: &str = "Плагин получит доступ ко всему: файлам, аккаунту, разговорам. \
                     Включайте, только если доверяете автору";

/// Messages of one author closer than this share a header.
const GROUP_MS: i64 = 5 * 60 * 1000;

impl Render for AppView {
    fn render(&mut self, _: &mut Window, cx: &mut Cx) -> impl IntoElement {
        let mixer = self.voice.as_ref().filter(|_| self.mixer).map(|v| v.channel);
        let content = match self.stage {
            Stage::Starting => empty("Sleep", "Подключение…").into_any_element(),
            Stage::SignedOut => self.sign_in_view(cx).into_any_element(),
            Stage::Main => {
                let right = match mixer {
                    Some(channel) => self.mixer_view(channel, cx).into_any_element(),
                    None => self.members_view(cx).into_any_element(),
                };
                div()
                    .size_full()
                    .flex()
                    .child(self.sidebar(cx))
                    .child(self.center_view(cx))
                    .child(right)
                    .into_any_element()
            }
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
            .children(self.notice.clone().map(|text| {
                div().absolute().bottom_5().left_0().right_0().flex().justify_center().child(
                    div()
                        .max_w(px(520.0))
                        .px_4()
                        .py_2()
                        .rounded_lg()
                        .shadow_lg()
                        .border_1()
                        .border_color(color::line())
                        .bg(color::raised())
                        .child(text),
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

    // ---- left: channels, voice, me ----

    fn sidebar(&self, cx: &mut Cx) -> impl IntoElement {
        let role = self.model.my_role();
        let host = self.settings.server.split("://").last().unwrap_or_default().to_owned();
        div()
            .w(px(256.0))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .bg(color::panel())
            .child(
                div()
                    .h(px(48.0))
                    .px_3()
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(color::line())
                    .child(div().truncate().font_weight(FontWeight::SEMIBOLD).child(host))
                    .when(role.can_invite(), |d| {
                        d.child(
                            icon_button("invite", "user-plus", "Создать приглашение")
                                .small()
                                .on_click(cx.listener(|this, _, _, _| this.backend.send(Command::CreateInvite))),
                        )
                    }),
            )
            .when(!self.online, |d| {
                d.child(div().px_3().py_1().text_xs().text_color(color::moon()).child("Нет связи, переподключаюсь…"))
            })
            .children(self.invite.clone().map(|code| self.invite_card(code, cx)))
            .child(
                div()
                    .id("channels")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .py_3()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(self.channel_group("Текстовые", ChannelKind::Text, cx))
                    .child(self.channel_group("Голосовые", ChannelKind::Voice, cx)),
            )
            .children(self.voice_panel(cx))
            .child(self.me_panel(cx))
    }

    fn invite_card(&self, code: String, cx: &mut Cx) -> impl IntoElement {
        let copy = code.clone();
        div()
            .m_2()
            .p_3()
            .rounded_lg()
            .bg(color::raised())
            .flex()
            .flex_col()
            .gap_2()
            .child(div().text_xs().text_color(color::muted()).child("Приглашение на одного человека"))
            .child(div().text_color(color::moon()).child(code))
            .child(Button::new("copy-invite").small().label("Скопировать и закрыть").on_click(cx.listener(
                move |this, _, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                    this.invite = None;
                    cx.notify();
                },
            )))
    }

    fn channel_group(&self, title: &'static str, kind: ChannelKind, cx: &mut Cx) -> impl IntoElement {
        let manage = self.model.my_role().can_manage_channels();
        let channels: Vec<_> = self.model.channels.iter().filter(|c| c.kind == kind).cloned().collect();
        let rows: Vec<AnyElement> = channels.iter().map(|c| self.channel_row(c, manage, cx)).collect();
        div()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(div().h_6().px_2().flex().items_center().justify_between().child(section(title)).when(manage, |d| {
                d.child(icon_button(("new-channel", kind as usize), "plus", "Новый канал").xsmall().on_click(
                    cx.listener(move |this, _, window, cx| {
                        this.creating = if this.creating == Some(kind) { None } else { Some(kind) };
                        this.fields.channel.update(cx, |s, cx| s.focus(window, cx));
                        cx.notify();
                    }),
                ))
            }))
            .when(self.creating == Some(kind), |d| {
                d.child(div().px_1().child(Input::new(&self.fields.channel).small()))
            })
            .children(rows)
    }

    fn channel_row(&self, channel: &Channel, manage: bool, cx: &mut Cx) -> AnyElement {
        let id = channel.id;
        let voice = channel.kind == ChannelKind::Voice;
        let active =
            if voice { self.voice.as_ref().is_some_and(|v| v.channel == id) } else { self.selected == Some(id) };
        let unread = self.model.unread.contains(&id);
        let deleting = self.deleting == Some(id);
        let group = SharedString::from(format!("channel-{id}"));
        let row = div()
            .id(("channel", id.0 as usize))
            .group(group.clone())
            .h(px(32.0))
            .px_2()
            .rounded_md()
            .flex()
            .items_center()
            .gap_2()
            .cursor_pointer()
            .text_color(if active || unread { color::text() } else { color::muted() })
            .when(active, |d| d.bg(color::raised()))
            .hover(|s| s.bg(color::raised().opacity(0.6)))
            .child(icon(if voice { "volume-2" } else { "hash" }).size_4().text_color(color::faint()))
            .child(
                div()
                    .flex_1()
                    .truncate()
                    .when(unread, |d| d.font_weight(FontWeight::SEMIBOLD))
                    .child(channel.name.clone()),
            )
            .when(manage, |d| {
                d.child(
                    div().when(!deleting, |d| d.invisible().group_hover(group, |s| s.visible())).child(
                        icon_button(
                            ("delete-channel", id.0 as usize),
                            "trash",
                            if deleting {
                                "Нажмите ещё раз, чтобы удалить"
                            } else {
                                "Удалить канал"
                            },
                        )
                        .xsmall()
                        .when(deleting, |b| b.danger())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.delete_channel(id);
                            cx.notify();
                        })),
                    ),
                )
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                if voice {
                    this.join_voice(id);
                    cx.notify();
                } else {
                    this.select(id, window, cx);
                }
            }));
        let people: Vec<_> = if voice {
            self.model.participants(id).into_iter().map(|p| self.participant_row(p, active, cx)).collect()
        } else {
            vec![]
        };
        div().flex().flex_col().child(row).children(people).into_any_element()
    }

    fn participant_row(&self, p: VoiceState, same_channel: bool, cx: &mut Cx) -> Stateful<Div> {
        let user = p.user_id;
        let name = self.model.name(user).to_owned();
        let can_watch = p.sharing && same_channel && Some(user) != self.model.me;
        div()
            .id(("participant", user.0 as usize))
            .h(px(30.0))
            .pl_7()
            .pr_2()
            .flex()
            .items_center()
            .gap_2()
            .child(avatar(&name, user.0, 22.0, self.model.speaking.contains(&user)))
            .child(div().flex_1().truncate().text_color(color::muted()).child(name))
            .when(p.deafened, |d| d.child(icon("headphone-off").size_3p5().text_color(color::faint())))
            .when(p.muted && !p.deafened, |d| d.child(icon("mic-off").size_3p5().text_color(color::faint())))
            .when(p.sharing && !can_watch, |d| d.child(icon("monitor-up").size_3p5().text_color(color::moon())))
            .when(can_watch, |d| {
                d.child(icon_button(("watch", user.0 as usize), "monitor-up", "Смотреть экран").xsmall().on_click(
                    cx.listener(move |this, _, window, cx| {
                        this.watch(user, window, cx);
                        cx.notify();
                    }),
                ))
            })
    }

    fn voice_panel(&self, cx: &mut Cx) -> Option<impl IntoElement> {
        let voice = self.voice.as_ref()?;
        let name = self.model.channel(voice.channel).map(|c| c.name.clone()).unwrap_or_default();
        Some(
            div()
                .px_3()
                .py_2()
                .border_t_1()
                .border_color(color::line())
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(if voice.connected {
                            div().text_color(color::voice()).child("На связи")
                        } else {
                            div().text_color(color::moon()).child("Подключение…")
                        })
                        .child(div().truncate().text_xs().text_color(color::muted()).child(name)),
                )
                .children(self.settings.with_files().into_iter().map(|extension| {
                    icon_button(extension.id, "music", extension.name).on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_files(extension);
                        cx.notify();
                    }))
                }))
                .child(if voice.sharing {
                    icon_button("share", "monitor-off", "Остановить демонстрацию").danger().on_click(cx.listener(
                        |this, _, _, cx| {
                            this.toggle_share();
                            cx.notify();
                        },
                    ))
                } else {
                    icon_button("share", "monitor-up", "Показать экран").disabled(!voice.connected).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.toggle_share();
                            cx.notify();
                        }),
                    )
                })
                .child(
                    icon_button("leave", "phone-off", "Выйти из канала")
                        .on_click(cx.listener(|this, _, _, _| this.backend.send(Command::LeaveVoice))),
                ),
        )
    }

    fn me_panel(&self, cx: &mut Cx) -> impl IntoElement {
        let (id, name) = self.model.me.map_or((0, String::new()), |id| (id.0, self.model.name(id).to_owned()));
        let speaking = self.model.me.is_some_and(|id| self.model.speaking.contains(&id));
        let quiet = self.muted || self.deafened;
        div()
            .h(px(54.0))
            .px_3()
            .border_t_1()
            .border_color(color::line())
            .flex()
            .items_center()
            .gap_1()
            .child(avatar(&name, id, 30.0, speaking))
            .child(div().flex_1().ml_1().truncate().child(name))
            .child(
                icon_button(
                    "mute",
                    if quiet { "mic-off" } else { "mic" },
                    if quiet { "Включить микрофон" } else { "Выключить микрофон" },
                )
                .small()
                .when(quiet, |b| b.danger())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_muted();
                    cx.notify();
                })),
            )
            .child(
                icon_button(
                    "deafen",
                    if self.deafened { "headphone-off" } else { "headphones" },
                    if self.deafened { "Включить звук" } else { "Выключить звук" },
                )
                .small()
                .when(self.deafened, |b| b.danger())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_deafened();
                    cx.notify();
                })),
            )
            .child(icon_button("settings", "settings", "Настройки").small().on_click(cx.listener(|this, _, _, cx| {
                this.open_settings();
                cx.notify();
            })))
    }

    // ---- centre ----

    fn center_view(&self, cx: &mut Cx) -> impl IntoElement {
        let body = match (self.center, self.watching) {
            (Center::Settings, _) => self.settings_view(cx).into_any_element(),
            (Center::SharePicker, _) => self.picker_view(cx).into_any_element(),
            (Center::Files(id), _) => match Extension::find(id) {
                Some(extension) => self.files_view(extension, cx).into_any_element(),
                None => self.chat_view(cx).into_any_element(),
            },
            (Center::Chat, Some(user)) => self.screen_view(user, cx).into_any_element(),
            (Center::Chat, None) => self.chat_view(cx).into_any_element(),
        };
        div().flex_1().min_w_0().h_full().flex().flex_col().child(body)
    }

    fn header(&self, title: impl Into<SharedString>, close: Option<AnyElement>) -> impl IntoElement {
        div()
            .h(px(48.0))
            .flex_none()
            .px_4()
            .flex()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(color::line())
            .child(div().truncate().font_weight(FontWeight::SEMIBOLD).child(title.into()))
            .children(close)
    }

    fn close_button(&self, cx: &mut Cx) -> AnyElement {
        icon_button("close", "x", "Закрыть")
            .small()
            .on_click(cx.listener(|this, _, _, cx| {
                this.center = Center::Chat;
                cx.notify();
            }))
            .into_any_element()
    }

    fn chat_view(&self, cx: &mut Cx) -> impl IntoElement {
        let channel = self.selected.and_then(|id| self.model.channel(id));
        let Some(channel) = channel else {
            return div().size_full().child(empty("Нет текстовых каналов", "Их создаёт владелец или администратор"));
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
            .child(self.header(format!("# {}", channel.name), None))
            .child(div().flex_1().min_h_0().pb_2().child(messages))
            .child(
                div()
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
            .child(div().h_6().px_4().text_xs().text_color(color::muted()).child(typing))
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
        let body = div()
            .flex_1()
            .min_w_0()
            .when(!grouped, |d| {
                d.child(
                    div()
                        .flex()
                        .items_baseline()
                        .gap_2()
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(name.clone()))
                        .child(div().text_xs().text_color(color::faint()).child(clock(m.created_at))),
                )
            })
            .child(div().child(m.content.clone()))
            .when(m.edited_at.is_some(), |d| d.child(div().text_xs().text_color(color::faint()).child("изменено")));
        div()
            .id(("message", id.0 as usize))
            .group(group.clone())
            .w_full()
            .px_4()
            // Padding, not margin: the list measures rows without margins.
            .pt(px(if grouped { 2.0 } else { 14.0 }))
            .pb(px(2.0))
            .flex()
            .gap_3()
            .hover(|s| s.bg(color::raised().opacity(0.35)))
            .child(if grouped { div().w(px(36.0)).flex_none() } else { avatar(&name, author.0, 36.0, false) })
            .child(body)
            .when(deletable, |d| {
                d.child(
                    div().invisible().group_hover(group, |s| s.visible()).child(
                        icon_button(("delete-message", id.0 as usize), "trash", "Удалить сообщение")
                            .xsmall()
                            .on_click(cx.listener(move |this, _, _, _| this.backend.send(Command::DeleteMessage(id)))),
                    ),
                )
            })
            .into_any_element()
    }

    fn screen_view(&self, user: UserId, cx: &mut Cx) -> impl IntoElement {
        let title = match &self.picture {
            Some((width, height)) => format!("Экран: {} · {width}×{height}", self.model.name(user)),
            None => format!("Экран: {}", self.model.name(user)),
        };
        let volume = self.settings.volume(user, Heard::Screen);
        let step = |id, label, to: Option<u32>| {
            Button::new(id).xsmall().outline().label(label).disabled(to.is_none()).on_click(cx.listener(
                move |this, _, _, cx| {
                    if let Some(to) = to {
                        this.set_volume(user, Heard::Screen, to);
                        cx.notify();
                    }
                },
            ))
        };
        let volume = div()
            .flex()
            .items_center()
            .gap_2()
            .text_xs()
            .child(icon("volume-2").size_4().text_color(color::faint()))
            .child(step("quieter", "−", volume.checked_sub(10)))
            .child(div().w(px(40.0)).text_center().child(format!("{volume} %")))
            .child(step("louder", "+", Some(volume + 10).filter(|v| *v <= Volumes::MAX)));
        let close = icon_button("stop-watching", "x", "Закрыть").small().on_click(cx.listener(|this, _, _, cx| {
            this.stop_watching(cx);
            cx.notify();
        }));
        let picture = self
            .image
            .clone()
            .map(|i| gpui::img(i).object_fit(gpui::ObjectFit::Contain).size_full().into_any_element());
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.header(
                title,
                Some(div().flex().flex_none().items_center().gap_3().child(volume).child(close).into_any_element()),
            ))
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
    }

    fn picker_view(&self, cx: &mut Cx) -> impl IntoElement {
        let body = match &self.sources {
            None if !self.can_share() => {
                empty("Для демонстрации нужен видеоплагин", crate::plugins::INSTALL_VIDEO).into_any_element()
            }
            None => empty("", "Ищу экраны и окна…").into_any_element(),
            Some(sources) if sources.is_empty() => empty("", "Показать нечего").into_any_element(),
            Some(sources) => {
                let rows: Vec<_> = sources
                    .iter()
                    .enumerate()
                    .map(|(i, source)| {
                        div()
                            .id(("source", i))
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .cursor_pointer()
                            .when(self.chosen == Some(i), |d| d.bg(color::raised()).text_color(color::moon()))
                            .hover(|s| s.bg(color::raised()))
                            .truncate()
                            .child(source.title.clone())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.chosen = Some(i);
                                cx.notify();
                            }))
                    })
                    .collect();
                div().id("sources").size_full().overflow_y_scroll().p_3().children(rows).into_any_element()
            }
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.header("Что показать", Some(self.close_button(cx))))
            .child(div().flex_1().min_h_0().child(body))
            .children(self.sources.as_ref().is_some_and(|s| !s.is_empty()).then(|| self.picker_footer(cx)))
    }

    /// The sound, which need not belong to what is shown, and the start.
    fn picker_footer(&self, cx: &mut Cx) -> impl IntoElement {
        let set = |id: &'static str, label: &'static str, listen: Option<Listen>| {
            choice(id, label, self.listen == listen).on_click(cx.listener(move |this, _, _, cx| {
                this.listen = listen.clone();
                cx.notify();
            }))
        };
        let sound = if self.can_share_sound() {
            let apps = self.apps.iter().enumerate().map(|(i, app)| {
                let on = matches!(&self.listen, Some(Listen::Apps(chosen)) if chosen.contains(&app.id));
                let id = app.id.clone();
                choice(("app", i), app.name.clone(), on).on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_app(&id);
                    cx.notify();
                }))
            });
            let apps = div().id("apps").max_h(px(150.0)).overflow_y_scroll().flex().flex_wrap().gap_2().children(apps);
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().flex().gap_2().child(set("sound-none", "Без звука", None)).child(set(
                    "sound-all",
                    "Весь компьютер",
                    Some(Listen::Everything),
                )))
                .when(!self.apps.is_empty(), |d| {
                    d.child(div().text_xs().text_color(color::muted()).child("Или одна или несколько программ:"))
                        .child(apps)
                })
        } else {
            div().text_xs().text_color(color::muted()).child("Включённые плагины не умеют передавать звук")
        };
        div()
            .flex_none()
            .p_4()
            .border_t_1()
            .border_color(color::line())
            .flex()
            .flex_col()
            .gap_3()
            .child(section("Звук"))
            .child(sound)
            .child(
                div().flex().justify_end().child(
                    Button::new("start-share")
                        .primary()
                        .label("Начать демонстрацию")
                        .disabled(self.chosen.is_none())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.start_share();
                            cx.notify();
                        })),
                ),
            )
    }

    fn settings_view(&self, cx: &mut Cx) -> impl IntoElement {
        let quality = div().flex().gap_2().children(Quality::ALL.map(|q| {
            choice(("quality", q as usize), q.label(), self.settings.stream_quality == q).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.settings.stream_quality = q;
                    this.save_settings();
                    cx.notify();
                },
            ))
        }));
        let fps = div().flex().gap_2().children([30u32, 60].map(|f| {
            choice(("fps", f as usize), format!("{f} к/с"), self.settings.stream_fps == f).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.settings.stream_fps = f;
                    this.save_settings();
                    cx.notify();
                },
            ))
        }));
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
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(section("Демонстрация экрана"))
                        .child(quality)
                        .child(fps)
                        .child(div().text_xs().text_color(color::muted()).child("Действует со следующей демонстрации")),
                )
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
                let value = param.repair(values.get(param.id).copied());
                let id = control_id(track, index, n);
                let control = match param.control {
                    Control::Switch => Switch::new(("param", id))
                        .small()
                        .checked(value != 0.0)
                        .on_click(cx.listener(move |this, on: &bool, _, cx| {
                            this.set_value(track, index, param, f32::from(*on));
                            cx.notify();
                        }))
                        .into_any_element(),
                    Control::Range { min, max, step, unit } => {
                        let button = |name, label, to: f32, usable| {
                            Button::new((name, id)).xsmall().outline().label(label).disabled(!usable).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.set_value(track, index, param, to);
                                    cx.notify();
                                }),
                            )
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
                div().flex().items_center().justify_between().text_xs().child(param.name).child(control)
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

    // ---- right: volumes or members ----

    fn right_panel(&self, title: impl Into<SharedString>, button: Option<Button>, cx: &mut Cx) -> Div {
        let button = button.map(|b| {
            b.small().on_click(cx.listener(|this, _, _, cx| {
                this.mixer = !this.mixer;
                cx.notify();
            }))
        });
        div().flex_none().h_full().bg(color::panel()).flex().flex_col().child(
            div()
                .h(px(48.0))
                .px_3()
                .flex()
                .items_center()
                .justify_between()
                .border_b_1()
                .border_color(color::line())
                .text_color(color::muted())
                .child(title.into())
                .children(button),
        )
    }

    /// A slider for everything that is heard in the voice channel.
    fn mixer_view(&mut self, channel: ChannelId, cx: &mut Cx) -> impl IntoElement + use<> {
        // Of our own sounds, we hear the clips.
        let clips = !self.settings.with_files().is_empty();
        let mut people = vec![];
        for p in self.model.participants(channel) {
            let mine = Some(p.user_id) == self.model.me;
            let faders = [
                (Heard::Voice, "mic", "Голос", !mine),
                (Heard::Sounds, "music", "Саундпад", !mine || clips),
                (Heard::Screen, "monitor-up", "Стрим", !mine && p.sharing),
            ];
            let rows: Vec<_> = faders
                .into_iter()
                .filter(|(.., shown)| *shown)
                .map(|(heard, symbol, label, _)| self.fader_row(p.user_id, heard, symbol, label, cx))
                .collect();
            if rows.is_empty() {
                continue;
            }
            let name = self.model.name(p.user_id).to_owned();
            let speaking = self.model.speaking.contains(&p.user_id);
            let title = if mine { format!("{name} (вы)") } else { name.clone() };
            let head = div()
                .flex()
                .items_center()
                .gap_2()
                .child(avatar(&name, p.user_id.0, 26.0, speaking))
                .child(div().flex_1().truncate().child(title));
            people.push(div().flex().flex_col().gap_1().child(head).children(rows));
        }
        let body = if people.is_empty() {
            empty("Здесь только вы", "Когда кто-нибудь зайдёт, появится его громкость").into_any_element()
        } else {
            div()
                .id("mixer")
                .size_full()
                .overflow_y_scroll()
                .p_3()
                .flex()
                .flex_col()
                .gap_5()
                .children(people)
                .child(div().text_xs().text_color(color::muted()).child("Меняется только для вас"))
                .into_any_element()
        };
        self.right_panel("Громкость", Some(icon_button("mixer-close", "x", "Показать участников")), cx)
            .w(px(272.0))
            .child(div().flex_1().min_h_0().child(body))
    }

    fn fader_row(
        &mut self,
        user: UserId,
        heard: Heard,
        symbol: &'static str,
        label: &'static str,
        cx: &mut Cx,
    ) -> impl IntoElement + use<> {
        let volume = self.settings.volume(user, heard);
        let slider = self.fader(user, heard, cx);
        let symbol = icon(symbol).size_3p5().text_color(if volume == 0 { color::danger() } else { color::faint() });
        div()
            .h_7()
            .flex()
            .items_center()
            .gap_2()
            .text_xs()
            .child(symbol)
            .child(div().w(px(58.0)).flex_none().text_color(color::muted()).child(label))
            .child(
                div().flex_1().min_w_0().px_2().child(
                    Slider::new(&slider)
                        .bg(color::moon())
                        .text_color(color::text())
                        .accessibility_label(format!("{label}: {}", self.model.name(user))),
                ),
            )
            .child(
                div().w(px(52.0)).flex_none().flex().justify_end().child(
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

    fn members_view(&self, cx: &mut Cx) -> impl IntoElement {
        let members = self.model.members();
        let online = members.iter().filter(|u| self.model.online.contains(&u.id)).count();
        let rows = members.into_iter().map(|u| {
            let present = self.model.online.contains(&u.id);
            div()
                .h(px(36.0))
                .flex()
                .items_center()
                .gap_2()
                .when(!present, |d| d.opacity(0.45))
                .child(avatar(&u.display_name, u.id.0, 26.0, false))
                .child(div().flex_1().truncate().child(u.display_name.clone()))
                .children(
                    match u.role {
                        Role::Owner => Some("владелец"),
                        Role::Admin => Some("админ"),
                        Role::Member => None,
                    }
                    .map(|r| div().text_xs().text_color(color::faint()).child(r)),
                )
        });
        let mixer = self.voice.is_some().then(|| icon_button("mixer-open", "sliders-vertical", "Громкость каждого"));
        self.right_panel(format!("В сети: {online}"), mixer, cx)
            .w(px(216.0))
            .child(div().id("members").flex_1().min_h_0().overflow_y_scroll().px_3().py_2().children(rows))
    }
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
