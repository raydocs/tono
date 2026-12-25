//! The window and the tray icon: one copy for Windows and macOS.

pub mod backend;

use nsh_base::button;
use nsh_core::desktop::{QuitMode, WindowAttributes};
use nsh_core::element::ImageSrc;
use nsh_core::element::desktop::{
    MenuItem, current_window, quit, set_quit_mode, set_tray, tray, window,
};
use nsh_core::prelude::*;
use tono_lite_core::{Phase, copy};

pub const SIZE: (i32, i32) = (320, 220);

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
        .title("Tono")
        .default_size(size(px(SIZE.0 as f32), px(SIZE.1 as f32)))
        .attributes(attributes)
        .content(content)
}

/// What the window shows: the helper's state, or why the last press failed.
#[derive(Clone, PartialEq)]
struct Shown {
    phase: Phase,
    /// The helper holds the lock, so the button must offer to release it.
    armed: bool,
    detail: Option<String>,
}

fn shown() -> Shown {
    let view = backend::session().view();
    let failed = view.phase == Phase::Failed;
    Shown {
        phase: view.phase,
        armed: view.switch_on,
        // Nothing to press: the helper is missing or refused this app.
        detail: (failed && view.switch_disabled && !view.switch_on)
            .then(|| "后台服务没有运行".to_owned()),
    }
}

fn content() -> impl IntoElement {
    let state = signal(Shown {
        phase: Phase::Off,
        armed: false,
        detail: None,
    });
    let working = signal(false);
    let win = current_window();
    {
        let win = win.clone();
        win.clone().on_close_press(move |_| win.hide());
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    backend::watch(tx);
    spawn(async move {
        while rx.recv().await.is_some() {
            if !working.get_untracked() {
                state.set(shown());
            }
        }
    });

    let press = move || {
        if working.get_untracked() {
            return;
        }
        working.set(true);
        let release = state.with_untracked(|s| s.armed);
        let session = backend::session();
        backend::run(
            async move {
                if release {
                    session.disconnect().await;
                    Ok(())
                } else {
                    session.connect().await.map(|_| ())
                }
            },
            move |result: Result<(), String>| {
                working.set(false);
                let mut next = shown();
                if let Err(why) = result {
                    next.phase = Phase::Failed;
                    next.detail = Some(why);
                }
                state.set(next);
            },
        );
    };
    let title = move || state.with(|s| copy(s.phase).0);
    let detail = move || {
        state.with(|s| {
            s.detail
                .clone()
                .unwrap_or_else(|| copy(s.phase).1.to_owned())
        })
    };
    let action = move || match (working.get(), state.with(|s| s.armed)) {
        (true, _) => "请稍候",
        (false, true) => "断开",
        (false, false) => "连接",
    };

    effect(move || {
        let (title, action, busy) = (title(), action(), working.get());
        let phase = state.with(|s| s.phase);
        let (toggle, show) = (win.clone(), win.clone());
        set_tray(
            tray()
                .icon(ImageSrc::rgba(32, 32, icon(phase)))
                .tooltip(format!("Tono · {title}"))
                .on_click(move |_| {
                    if toggle.state().is_some_and(|s| s.visible) {
                        toggle.hide();
                    } else {
                        toggle.show();
                        toggle.focus();
                    }
                })
                .menu([
                    MenuItem::new("打开 Tono").on_select(move || {
                        show.show();
                        show.focus();
                    }),
                    MenuItem::new(action).disabled(busy).on_select(press),
                    MenuItem::separator(),
                    MenuItem::new("退出").on_select(quit),
                ]),
        );
    });

    view()
        .flex_1()
        .items_center()
        .justify_center()
        .gap(px(10.0))
        .p(px(20.0))
        .bg(AdaptiveColor::new(rgba(0xffffffff), rgba(0x1b1d20ff)))
        .child(view().w(px(14.0)).h(px(14.0)).rounded_full().bg(move || {
            let [r, g, b] = state.with(|s| color(s.phase));
            let value = u32::from_be_bytes([r, g, b, 255]);
            AdaptiveColor::new(rgba(value), rgba(value))
        }))
        .child(
            text(move || SharedString::from(title()))
                .text_size(px(20.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(ink),
        )
        .child(
            text(move || SharedString::from(detail()))
                .text_size(px(13.0))
                .text_color(|| AdaptiveColor::new(rgba(0x5b6268ff), rgba(0xb4bbc1ff))),
        )
        .child(
            button()
                .on_press(press)
                .disabled(move || working.get())
                .disabled_style(|s| s.opacity(0.5))
                .active(|s| s.opacity(0.75))
                .w(px(140.0))
                .py(px(9.0))
                .items_center()
                .justify_center()
                .rounded(px(8.0))
                .bg(AdaptiveColor::new(rgba(0x1c7c54ff), rgba(0x1c7c54ff)))
                .child(
                    text(move || SharedString::from(action()))
                        .text_size(px(14.0))
                        .text_color(|| AdaptiveColor::new(rgba(0xffffffff), rgba(0xffffffff))),
                ),
        )
}

fn ink() -> AdaptiveColor {
    AdaptiveColor::new(rgba(0x15181bff), rgba(0xf3f4f6ff))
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
