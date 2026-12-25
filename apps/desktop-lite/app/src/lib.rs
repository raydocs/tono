//! The window and the tray icon: one copy for Windows and macOS.

pub mod backend;

use std::future::Future;

use nsh_base::{button, input};
use nsh_core::Checked;
use nsh_core::desktop::{QuitMode, WindowAttributes};
use nsh_core::element::ImageSrc;
use nsh_core::element::desktop::{
    MenuItem, current_window, quit, set_quit_mode, set_tray, tray, window,
};
use nsh_core::prelude::*;
use tono_lite_core::{AccountView, Phase, copy};

pub const SIZE: (i32, i32) = (320, 440);

#[native_module("tono/lite")]
fn native(registry: &mut Registry) {
    registry.register::<App>();
}

#[component]
pub fn App() -> impl IntoElement {
    // Closing the window hides it. Quitting never releases the lock.
    set_quit_mode(QuitMode::Explicit);
    let mut attributes = WindowAttributes::default();
    attributes.close_on_press = Some(false);
    attributes.resizable = Some(false);
    attributes.maximizable = Some(false);
    window()
        .id("main")
        .title("Tono Lite")
        .default_size(size(px(SIZE.0 as f32), px(SIZE.1 as f32)))
        .attributes(attributes)
        .content(content)
}

/// What the window shows: the helper's state, the account, and why the last
/// press failed.
#[derive(Clone, PartialEq)]
struct Shown {
    phase: Phase,
    /// The helper holds the lock, so the button must offer to release it.
    armed: bool,
    helper_missing: bool,
    account: AccountView,
    problem: Option<String>,
}

fn shown() -> Shown {
    let session = backend::session();
    let view = session.view();
    Shown {
        phase: view.phase,
        armed: view.switch_on,
        // Nothing to press: the helper is missing or refused this app.
        helper_missing: view.phase == Phase::Failed && view.switch_disabled && !view.switch_on,
        account: session.account().view(),
        problem: None,
    }
}

/// The window's state and the one action that may run at a time.
#[derive(Clone, Copy)]
struct Screen {
    state: Signal<Shown>,
    working: Signal<bool>,
    /// The routes are being fetched. Never holds up Disconnect.
    loading: Signal<bool>,
}

impl Screen {
    fn with<T>(self, read: impl FnOnce(&Shown) -> T) -> T {
        self.state.with(read)
    }

    fn act<Fut>(self, work: Fut)
    where
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        if self.working.get_untracked() {
            return;
        }
        self.working.set(true);
        backend::run(work, move |result| {
            self.working.set(false);
            let mut next = shown();
            next.problem = result.err();
            self.state.set(next);
        });
    }

    fn load(self) {
        if self.loading.get_untracked() {
            return;
        }
        self.loading.set(true);
        let session = backend::session();
        let work = async move { session.account().refresh().await };
        backend::run(work, move |result| {
            self.loading.set(false);
            if !self.working.get_untracked() {
                let mut next = shown();
                next.problem = result.err();
                self.state.set(next);
            }
        });
    }

    fn press(self) {
        let release = self.state.with_untracked(|s| s.armed);
        let session = backend::session();
        self.act(async move {
            if release {
                session.disconnect().await;
                return Ok(());
            }
            session.connect().await.map(|_| ())
        });
    }
}

fn content() -> impl IntoElement {
    let screen = Screen {
        state: signal(shown()),
        working: signal(false),
        loading: signal(false),
    };
    let win = current_window();
    {
        let win = win.clone();
        win.clone().on_close_press(move |_| win.hide());
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    backend::watch(tx);
    spawn(async move {
        while rx.recv().await.is_some() {
            if !screen.working.get_untracked() {
                let mut next = shown();
                next.problem = screen.state.with_untracked(|s| s.problem.clone());
                screen.state.set(next);
            }
        }
    });
    let signed_in = move || screen.with(|s| s.account.email.is_some());
    if signed_in() {
        screen.load();
    }

    effect(move || {
        let (title, action) = (title(screen), action(screen));
        let idle = !screen.working.get() && (signed_in() || screen.with(|s| s.armed));
        let phase = screen.with(|s| s.phase);
        let (toggle, show) = (win.clone(), win.clone());
        set_tray(
            tray()
                .icon(ImageSrc::rgba(32, 32, icon(phase)))
                .tooltip(format!("Tono Lite · {title}"))
                .on_click(move |_| {
                    if toggle.state().is_some_and(|s| s.visible) {
                        toggle.hide();
                    } else {
                        toggle.show();
                        toggle.focus();
                    }
                })
                .menu([
                    MenuItem::new("打开 Tono Lite").on_select(move || {
                        show.show();
                        show.focus();
                    }),
                    MenuItem::new(action)
                        .disabled(!idle)
                        .on_select(move || screen.press()),
                    MenuItem::separator(),
                    MenuItem::new("退出").on_select(quit),
                ]),
        );
    });

    view()
        .flex_1()
        .p(px(20.0))
        .gap(px(14.0))
        .bg(pair(0xffffffff, 0x1b1d20ff))
        // A lock that is still closed can be opened without an account.
        .child(when(
            move || signed_in() || screen.with(|s| s.armed),
            move || connection(screen),
        ))
        .child(when(signed_in, move || routes(screen)))
        .child(when(move || !signed_in(), move || sign_in(screen)))
        .child(
            text(move || {
                SharedString::from(screen.with(|s| s.problem.clone()).unwrap_or_default())
            })
            .text_size(px(13.0))
            .text_center()
            .text_color(|| pair(0xb3261eff, 0xff8a80ff))
            .style_when(move || screen.with(|s| s.problem.is_none()), |s| s.hidden()),
        )
        .child(when(signed_in, move || {
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    text(move || {
                        SharedString::from(
                            screen.with(|s| s.account.email.clone()).unwrap_or_default(),
                        )
                    })
                    .flex_1()
                    .min_w(px(0.0))
                    .number_of_lines(1)
                    .text_size(px(12.0))
                    .text_color(muted),
                )
                .child(link(screen, "退出登录", move || {
                    let session = backend::session();
                    screen.act(async move { session.sign_out().await });
                }))
        }))
}

fn title(screen: Screen) -> &'static str {
    screen.with(|s| copy(s.phase).0)
}

fn action(screen: Screen) -> &'static str {
    match (screen.working.get(), screen.with(|s| s.armed)) {
        (true, _) => "请稍候",
        (false, true) => "断开",
        (false, false) => "连接",
    }
}

fn connection(screen: Screen) -> impl IntoElement {
    view()
        .items_center()
        .gap(px(8.0))
        .child(view().w(px(14.0)).h(px(14.0)).rounded_full().bg(move || {
            let [r, g, b] = screen.with(|s| color(s.phase));
            let value = u32::from_be_bytes([r, g, b, 255]);
            pair(value, value)
        }))
        .child(
            text(move || title(screen))
                .text_size(px(20.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(ink),
        )
        .child(
            text(move || {
                screen.with(|s| match s.helper_missing {
                    true => "后台服务没有运行",
                    false => copy(s.phase).1,
                })
            })
            .text_size(px(13.0))
            .text_color(muted),
        )
        .child(main_button(
            screen,
            move || action(screen),
            || true,
            move || screen.press(),
        ))
}

/// The routes, the chosen one marked. Choosing one while connected moves the
/// connection to it.
fn routes(screen: Screen) -> impl IntoElement {
    view()
        .flex_1()
        .min_h(px(0.0))
        .gap(px(6.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(text("线路").text_size(px(13.0)).text_color(muted))
                .child(link(screen, "刷新", move || screen.load())),
        )
        .child(scroll().flex_1().child(dynamic(move || {
            let account = screen.with(|s| s.account.clone());
            let empty = account.routes.is_empty().then(|| {
                text(move || match screen.working.get() {
                    true => "正在加载线路",
                    false => "还没有线路",
                })
                .text_size(px(13.0))
                .text_color(muted)
            });
            view()
                .role(AccessibilityRole::Radiogroup)
                .label("线路")
                .gap(px(2.0))
                .children(empty)
                .children(account.routes.into_iter().map(|name| {
                    let chosen = account.route.as_ref() == Some(&name);
                    route(screen, name, chosen)
                }))
        })))
}

fn route(screen: Screen, name: String, chosen: bool) -> impl IntoElement {
    let label = name.clone();
    view()
        .focusable(true)
        .role(AccessibilityRole::Radio)
        .label(name.clone())
        .accessibility_state(AccessibilityState {
            checked: Some(if chosen {
                Checked::True
            } else {
                Checked::False
            }),
            ..Default::default()
        })
        .on_press(move || {
            if !chosen {
                let (session, name) = (backend::session(), name.clone());
                screen.act(async move { session.choose(&name).await });
            }
        })
        .flex_row()
        .items_center()
        .justify_between()
        .px(px(10.0))
        .py(px(7.0))
        .rounded(px(6.0))
        .bg(if chosen {
            pair(0x1c7c541f, 0x1c7c5447)
        } else {
            AdaptiveColor::TRANSPARENT
        })
        .child(
            text(label)
                .flex_1()
                .min_w(px(0.0))
                .number_of_lines(1)
                .text_size(px(13.0))
                .text_color(ink),
        )
        .child(chosen.then(|| text("✓").text_size(px(13.0)).text_color(ink)))
}

/// The email, then the code sent to it.
fn sign_in(screen: Screen) -> impl IntoElement {
    let email = signal(String::new());
    let code = signal(String::new());
    let awaiting = move || screen.with(|s| s.account.awaiting_code);
    let send = move || {
        let (session, email) = (backend::session(), email.get_untracked());
        code.set(String::new());
        screen.act(async move { session.account().send_code(&email).await });
    };
    let verify = move || {
        let (session, code) = (backend::session(), code.get_untracked());
        screen.act(async move {
            session.account().sign_in(&code).await?;
            session.account().refresh().await
        });
    };
    view()
        .flex_1()
        .justify_center()
        .gap(px(12.0))
        .child(
            text("登录 Tono")
                .text_center()
                .text_size(px(20.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(ink),
        )
        .child(when(
            move || !awaiting(),
            move || {
                view()
                    .gap(px(12.0))
                    .items_center()
                    .child(field(screen, email, "邮箱地址", send))
                    .child(main_button(
                        screen,
                        move || match screen.working.get() {
                            true => "请稍候",
                            false => "获取验证码",
                        },
                        move || email.with(|e| !e.trim().is_empty()),
                        send,
                    ))
            },
        ))
        .child(when(awaiting, move || {
            view()
                .gap(px(12.0))
                .items_center()
                .child(
                    text(move || {
                        SharedString::from(format!("验证码已发到 {}", email.get().trim()))
                    })
                    .text_size(px(13.0))
                    .text_color(muted),
                )
                .child(field(screen, code, "验证码", verify))
                .child(main_button(
                    screen,
                    move || match screen.working.get() {
                        true => "请稍候",
                        false => "登录",
                    },
                    move || code.with(|c| !c.trim().is_empty()),
                    verify,
                ))
                .child(
                    view()
                        .flex_row()
                        .gap(px(20.0))
                        .child(link(screen, "重新发送", send))
                        .child(link(screen, "换一个邮箱", move || {
                            backend::session().account().forget_code();
                            screen.state.set(shown());
                        })),
                )
        }))
}

fn field(
    screen: Screen,
    value: Signal<String>,
    label: &'static str,
    submit: impl Fn() + 'static,
) -> impl IntoElement {
    input()
        .value(move || value.get())
        .on_change(move |text: &str| value.set(text.to_owned()))
        .on_submit(move |_: &str| submit())
        .submit_behavior(nsh_core::SubmitBehavior::Submit)
        .auto_focus(true)
        .readonly(move || screen.working.get())
        .placeholder(label)
        .label(label)
        .placeholder_color(rgba(0x80878dff))
        .w(px(240.0))
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(hairline)
        .text_size(px(14.0))
        .text_color(ink)
}

fn main_button(
    screen: Screen,
    label: impl Fn() -> &'static str + 'static,
    ready: impl Fn() -> bool + 'static,
    press: impl Fn() + 'static,
) -> impl IntoElement {
    button()
        .on_press(press)
        .disabled(move || screen.working.get() || !ready())
        .disabled_style(|s| s.opacity(0.5))
        .active(|s| s.opacity(0.75))
        .w(px(140.0))
        .py(px(9.0))
        .items_center()
        .justify_center()
        .rounded(px(8.0))
        .bg(pair(0x1c7c54ff, 0x1c7c54ff))
        .child(
            text(label)
                .text_size(px(14.0))
                .text_color(|| pair(0xffffffff, 0xffffffff)),
        )
}

fn link(screen: Screen, label: &'static str, press: impl Fn() + 'static) -> impl IntoElement {
    button()
        .on_press(press)
        .disabled(move || screen.working.get())
        .disabled_style(|s| s.opacity(0.5))
        .active(|s| s.opacity(0.75))
        .child(
            text(label)
                .text_size(px(12.0))
                .text_color(|| pair(0x1c7c54ff, 0x6fcf9fff)),
        )
}

fn pair(light: u32, dark: u32) -> AdaptiveColor {
    AdaptiveColor::new(rgba(light), rgba(dark))
}

fn ink() -> AdaptiveColor {
    pair(0x15181bff, 0xf3f4f6ff)
}

fn muted() -> AdaptiveColor {
    pair(0x5b6268ff, 0xb4bbc1ff)
}

fn hairline() -> AdaptiveColor {
    pair(0x0000001f, 0xffffff2b)
}

fn color(phase: Phase) -> [u8; 3] {
    match phase {
        Phase::Connected => [28, 124, 84],
        Phase::Off => [120, 128, 134],
        Phase::Failed => [188, 46, 23],
        _ => [190, 110, 10],
    }
}

/// A filled disc in the state's colour, 32 by 32.
fn icon(phase: Phase) -> Vec<u8> {
    let [r, g, b] = color(phase);
    (0..32 * 32)
        .flat_map(|i| {
            let (x, y) = ((i % 32) as f32 - 15.5, (i / 32) as f32 - 15.5);
            let edge = (14.0 - x.hypot(y)).clamp(0.0, 1.0);
            [r, g, b, (edge * 255.0) as u8]
        })
        .collect()
}
