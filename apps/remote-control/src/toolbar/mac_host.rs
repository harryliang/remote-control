//! The title bar's menus when the host is a Mac. They look like the Windows
//! ones but offer what a Mac has: its displays and windows, the privacy
//! screen, Mac shortcuts and Force Quit; no virtual displays, display scale
//! or Ctrl+Alt+Del. The Windows menus are left as they are.
//!
//! Text stays in words ("Command", not "⌘"): Microsoft YaHei UI has no Mac
//! key symbols.

use super::*;
use crate::mac_keys::{self, SHORTCUTS};

fn display_name(n: usize) -> String {
    if n == 1 {
        tr("主屏 1", "Primary 1").into()
    } else if is_en() {
        format!("Display {n}")
    } else {
        format!("屏幕 {n}")
    }
}

/// Tooltips that differ from a Windows host's.
pub(super) fn tip(part: Part, look: &Look) -> Option<String> {
    match part {
        Part::Monitor if !window::detached() => {
            let (current, count) = window::monitors();
            (count > 0).then(|| {
                if is_en() {
                    format!("Display {}/{count} (switch, pull windows)", current + 1)
                } else {
                    format!("屏幕 {}/{count}（切屏、拉窗口）", current + 1)
                }
            })
        }
        Part::More if window::detached() => {
            Some(tr("更多：Mac 快捷键、终端、指南", "More: Mac shortcuts, terminal, guide").into())
        }
        Part::More => {
            let base = tr("更多：隐私屏、锁屏、Mac 快捷键、终端", "More: privacy screen, auto-lock, Mac shortcuts, terminal");
            Some(if !look.privacy_screen {
                base.into()
            } else if is_en() {
                format!("Privacy screen ON · {base}")
            } else {
                format!("隐私屏已开启 · {base}")
            })
        }
        _ => None,
    }
}

/// A red line with a ×, on top of a menu.
fn error_banner(elems: &mut Vec<MonElem>, px: &dyn Fn(i32) -> i32, pal: &Pal, pad: i32, w: i32, y: &mut i32, err: &str) {
    let bh = px(26);
    let dismiss_w = px(22);
    elems.push(MonElem::Fill {
        r: rect(pad + px(4), *y, w - pad - px(4), *y + bh),
        radius: px(8),
        fill: Some(pal.red_tint),
        outline: Some((pal.red, 1)),
    });
    elems.push(MonElem::Text {
        r: rect(pad + px(12), *y, w - pad - dismiss_w - px(6), *y + bh),
        text: err.into(),
        color: pal.red_fg,
        center: false,
        font: MonFont::Small,
    });
    elems.push(MonElem::Button {
        r: rect(w - pad - dismiss_w - px(4), *y + px(2), w - pad - px(6), *y + bh - px(2)),
        radius: px(6),
        text: "×".into(),
        action: MonAction::DismissErr,
        style: BtnStyle::Danger,
        active: false,
        disabled: false,
        font: MonFont::Small,
    });
    *y += bh + px(6);
}

/// `‹  title` at the top of a sub-view, then a line.
fn sub_header(elems: &mut Vec<MonElem>, px: &dyn Fn(i32) -> i32, pal: &Pal, pad: i32, w: i32, y: &mut i32, title: &str, back: MonAction) {
    let mh_h = px(26);
    let back_w = px(24);
    elems.push(MonElem::Button {
        r: rect(pad + px(4), *y + px(2), pad + px(4) + back_w, *y + mh_h - px(2)),
        radius: px(6),
        text: String::new(),
        action: back,
        style: BtnStyle::Row,
        active: false,
        disabled: false,
        font: MonFont::Bold,
    });
    elems.push(MonElem::Text {
        r: rect(pad + px(4), *y + px(1), pad + px(4) + back_w, *y + mh_h - px(3)),
        text: "‹".into(),
        color: pal.text,
        center: true,
        font: MonFont::Bold,
    });
    elems.push(MonElem::Text {
        r: rect(pad + px(4) + back_w + px(4), *y, w - pad - px(8), *y + mh_h),
        text: title.into(),
        color: pal.text,
        center: false,
        font: MonFont::Bold,
    });
    *y += mh_h + px(4);
    elems.push(MonElem::Line { l: pad + px(6), r: w - pad - px(6), y: *y });
    *y += px(8);
}

/// A small grey heading inside a sub-view.
fn section(elems: &mut Vec<MonElem>, px: &dyn Fn(i32) -> i32, pal: &Pal, pad: i32, w: i32, y: &mut i32, title: &str) {
    elems.push(MonElem::Text {
        r: rect(pad + px(10), *y, w - pad - px(10), *y + px(16)),
        text: title.into(),
        color: pal.text3,
        center: false,
        font: MonFont::Tiny,
    });
    *y += px(20);
}

/// `label ……… [keys]`, the keys in a grey pill at the right.
#[allow(clippy::too_many_arguments)]
fn key_row(c: &Canvas, f_xs: HFONT, elems: &mut Vec<MonElem>, px: &dyn Fn(i32) -> i32, pal: &Pal, pad: i32, w: i32, y: i32, rh: i32, label: &str, keys: &str) {
    let pill_h = px(20);
    let kw = c.text_width(keys, f_xs) + px(12);
    let kl = w - pad - px(8) - kw;
    let kt = y + (rh - pill_h) / 2;
    elems.push(MonElem::Text {
        r: rect(pad + px(10), y, kl - px(8), y + rh),
        text: label.into(),
        color: pal.text,
        center: false,
        font: MonFont::Small,
    });
    elems.push(MonElem::Fill { r: rect(kl, kt, kl + kw, kt + pill_h), radius: px(6), fill: Some(pal.hover), outline: None });
    elems.push(MonElem::Text {
        r: rect(kl, kt, kl + kw, kt + pill_h),
        text: keys.into(),
        color: pal.text2,
        center: true,
        font: MonFont::Tiny,
    });
}

/// An on/off switch at the right of a row.
fn switch(elems: &mut Vec<MonElem>, px: &dyn Fn(i32) -> i32, pal: &Pal, right: i32, y: i32, rh: i32, on: bool) {
    let sw_w = px(28);
    let sw_h = px(16);
    let knob_d = px(12);
    let sw_l = right - sw_w;
    let sw_t = y + (rh - sw_h) / 2;
    elems.push(MonElem::Fill {
        r: rect(sw_l, sw_t, right, sw_t + sw_h),
        radius: sw_h / 2,
        fill: Some(if on { pal.green } else { pal.slider_track }),
        outline: None,
    });
    let knob_x = if on { right - px(2) - knob_d } else { sw_l + px(2) };
    elems.push(MonElem::Fill {
        r: rect(knob_x, sw_t + px(2), knob_x + knob_d, sw_t + px(2) + knob_d),
        radius: knob_d / 2,
        fill: Some(pal.slider_knob),
        outline: None,
    });
}

/// 显示器: the Mac's displays, and its windows on the others to pull over.
pub(super) fn monitor_menu_layout(px: &dyn Fn(i32) -> i32, _st: &State, look: &Look, pal: &Pal) -> MonLayout {
    let mut c = Canvas::offscreen(1, 1, rgb(pal.pop_bg));
    let f = c.font(px(13), false);
    let f_sm = c.font(px(12), false);
    let f_xs = c.font(px(11), false);
    let pad = px(8);
    let is_detached = window::detached();
    let names: Vec<String> = (1..=look.monitor_list.len()).map(display_name).collect();
    let specs: Vec<String> = look.monitor_list.iter().map(|m| format!("{}×{} · {}Hz", m.width, m.height, m.hz)).collect();
    let mut need_w = if is_detached { px(320) } else { px(340) };
    for (name, spec) in names.iter().zip(&specs) {
        need_w = need_w.max(pad * 2 + px(33) + c.text_width(name, f) + px(16) + c.text_width(spec, f_sm) + px(8));
    }
    let w = need_w.min(px(450));
    let mut elems = Vec::new();
    let mut y = pad;

    if let Some(err) = &look.privacy_error {
        error_banner(&mut elems, px, pal, pad, w, &mut y, err);
    }
    let mh_h = px(26);
    elems.push(MonElem::Text {
        r: rect(pad + px(8), y, w - pad - px(8), y + mh_h),
        text: tr("显示器", "Displays").into(),
        color: pal.text3,
        center: false,
        font: MonFont::Small,
    });
    y += mh_h;

    if names.is_empty() {
        elems.push(MonElem::Text {
            r: rect(pad + px(10), y, w - pad - px(10), y + px(28)),
            text: tr("当前没有可用屏幕", "No displays available").into(),
            color: pal.text2,
            center: false,
            font: MonFont::Regular,
        });
        y += px(30);
    }
    for (idx, (name, spec)) in names.iter().zip(specs).enumerate() {
        let rh = px(34);
        let active = idx == look.monitor_idx;
        // The privacy screen covers every display of a Mac, so switching
        // stays allowed while it is on.
        elems.push(MonElem::Button {
            r: rect(pad, y, w - pad, y + rh),
            radius: px(8),
            text: String::new(),
            action: MonAction::SelectMonitor(idx, look.monitor_list[idx].id.clone()),
            style: BtnStyle::Row,
            active: false,
            disabled: false,
            font: MonFont::Regular,
        });
        elems.push(MonElem::Radio { cx: pad + px(16), cy: y + rh / 2, r: px(6), active });
        let name_l = pad + px(33);
        let name_w = c.text_width(name, f);
        elems.push(MonElem::Text {
            r: rect(name_l, y, name_l + name_w + 2, y + rh),
            text: name.clone(),
            color: pal.text,
            center: false,
            font: MonFont::Regular,
        });
        let spec_l = name_l + name_w + px(8);
        elems.push(MonElem::Text {
            r: rect(spec_l, y, (w - pad - px(8)).max(spec_l), y + rh),
            text: spec,
            color: pal.text2,
            center: false,
            font: MonFont::Small,
        });
        y += rh;
    }

    // Windows on the other displays: click one to pull it onto this display.
    let other_wins: Vec<&WindowDesc> = if !is_detached && look.input && look.monitor_list.len() > 1 {
        look.windows
            .iter()
            .filter(|win| {
                let m = win.monitor as usize;
                m != look.monitor_idx && m < look.monitor_list.len() && !win.title.is_empty()
            })
            .take(6)
            .collect()
    } else {
        Vec::new()
    };
    if !other_wins.is_empty() {
        y += px(4);
        elems.push(MonElem::Line { l: pad + px(6), r: w - pad - px(6), y });
        y += px(5);
        let wh_h = px(24);
        elems.push(MonElem::Text {
            r: rect(pad + px(8), y, w - pad - px(8), y + wh_h),
            text: tr("其他屏的窗口（点选拉到此屏）", "Other displays (click to pull here)").into(),
            color: pal.text3,
            center: false,
            font: MonFont::Small,
        });
        y += wh_h;
        let text_l = pad + px(33);
        for win in other_wins {
            let rh = px(32);
            elems.push(MonElem::Button {
                r: rect(pad, y, w - pad, y + rh),
                radius: px(8),
                text: String::new(),
                action: MonAction::PullWindow(win.hwnd),
                style: BtnStyle::Row,
                active: false,
                disabled: false,
                font: MonFont::Regular,
            });
            elems.push(MonElem::ActionIcon { cx: pad + px(16), cy: y + rh / 2, kind: ActionIconKind::PullWindow, color: pal.link });
            let src_name = names.get(win.monitor as usize).map(String::as_str).unwrap_or("");
            let pill_w = if src_name.is_empty() { 0 } else { c.text_width(src_name, f_xs) + px(14) };
            let text_r = if pill_w > 0 {
                let th = px(18);
                let pl = w - pad - px(8) - pill_w;
                let pt = y + (rh - th) / 2;
                elems.push(MonElem::Fill { r: rect(pl, pt, pl + pill_w, pt + th), radius: th / 2, fill: Some(pal.tag_host_bg), outline: None });
                elems.push(MonElem::Text {
                    r: rect(pl, pt, pl + pill_w, pt + th),
                    text: src_name.into(),
                    color: pal.text2,
                    center: true,
                    font: MonFont::Tiny,
                });
                pl - px(10)
            } else {
                w - pad - px(8)
            };
            let app = if win.app_name.is_empty() { win.title.as_str() } else { win.app_name.as_str() };
            let app_w = c.text_width(app, f);
            let show_sub = win.title != app;
            let app_r = if show_sub { (text_l + app_w + 2).min(text_r) } else { text_r };
            elems.push(MonElem::Text { r: rect(text_l, y, app_r, y + rh), text: app.into(), color: pal.text, center: false, font: MonFont::Regular });
            if show_sub && app_r + px(24) < text_r {
                elems.push(MonElem::Text {
                    r: rect(app_r + px(6), y, text_r, y + rh),
                    text: win.title.clone(),
                    color: pal.text2,
                    center: false,
                    font: MonFont::Small,
                });
            }
            y += rh;
        }
    }

    y += px(4);
    elems.push(MonElem::Text {
        r: rect(pad + px(10), y, w - pad - px(10), y + px(18)),
        text: tr("Ctrl+Alt+Shift+→ 切到下一块", "Ctrl+Alt+Shift+→ Next display").into(),
        color: pal.text3,
        center: false,
        font: MonFont::Tiny,
    });
    y += px(20);
    MonLayout { size: (w, y + pad), radius: px(12), elems }
}

/// ···: privacy screen, game mouse, Mac shortcuts, Force Quit, terminal, guide.
pub(super) fn more_menu_layout(px: &dyn Fn(i32) -> i32, st: &State, look: &Look, pal: &Pal) -> MonLayout {
    if st.more_guide {
        return guide_layout(px, pal);
    }
    if st.more_mac_keys {
        return keys_layout(px, pal);
    }
    let mut c = Canvas::offscreen(1, 1, rgb(pal.pop_bg));
    let f = c.font(px(13), false);
    let f_xs = c.font(px(11), false);
    let pad = px(6);
    let mut items: Vec<(ActionIconKind, &str, Option<&str>, MonAction)> = Vec::new();
    if look.input {
        items.push((
            ActionIconKind::GameMouse,
            tr("游戏鼠标", "Game mouse"),
            Some(window::game_mouse_how_to_leave()),
            MonAction::MoreGameMouse,
        ));
        items.push((ActionIconKind::SendSas, tr("Mac 快捷键", "Mac shortcuts"), Some(tr("切换应用等 ›", "App switcher… ›")), MonAction::MoreOpenMacKeys));
        items.push((ActionIconKind::ForceQuit, tr("强制退出应用", "Force Quit"), Some(mac_keys::FORCE_QUIT_PC), MonAction::MoreSendSas));
    }
    items.push((ActionIconKind::Terminal, tr("打开远程终端", "Open remote terminal"), Some("zsh"), MonAction::MoreTerminal));
    items.push((ActionIconKind::Guide, tr("使用指南", "User guide"), Some(tr("按键对应 ›", "Key map ›")), MonAction::MoreOpenGuide));

    let is_detached = window::detached();
    let mut need_w = if look.input && !is_detached { px(286) } else { px(236) };
    for (_, title, hint, _) in &items {
        let hint_w = hint.map_or(0, |h| px(16) + c.text_width(h, f_xs));
        need_w = need_w.max(pad * 2 + px(36) + c.text_width(title, f) + hint_w + px(14));
    }
    let w = need_w.min(px(340));
    let mut elems = Vec::new();
    let mut y = pad;

    if !is_detached && let Some(err) = &look.privacy_error {
        error_banner(&mut elems, px, pal, pad, w, &mut y, err);
    }

    // The privacy screen: as on Windows, but the Mac covers its own displays.
    if look.input && !is_detached {
        let pv_top_h = px(44);
        let sw_row_h = px(30);
        let pv_h = pv_top_h + if look.privacy_allowed { sw_row_h * 2 } else { 0 };
        let btn_txt = match look.privacy_pending {
            Some(true) => tr("正在开启…", "Turning on…"),
            Some(false) => tr("正在关闭…", "Turning off…"),
            None if look.privacy_screen => tr("关闭", "Turn off"),
            None => tr("开启", "Turn on"),
        };
        let btn_w = c.text_width(btn_txt, f_xs) + px(22);
        let btn_h = px(24);
        let btn_l = w - pad - px(8) - btn_w;
        let btn_t = y + (pv_top_h - btn_h) / 2;
        elems.push(MonElem::Fill {
            r: rect(pad + px(4), y, w - pad - px(4), y + pv_h),
            radius: px(8),
            fill: Some(if look.privacy_screen { pal.green_tint } else { pal.hover }),
            outline: look.privacy_screen.then_some((pal.green, 1)),
        });
        elems.push(MonElem::Text {
            r: rect(pad + px(12), y + px(5), btn_l - px(8), y + px(23)),
            text: if look.privacy_screen { tr("隐私屏已开启", "Privacy screen on") } else { tr("隐私屏", "Privacy screen") }.into(),
            color: if look.privacy_screen { pal.green_fg } else if look.privacy_allowed { pal.text } else { pal.text2 },
            center: false,
            font: MonFont::Bold,
        });
        let pv_sub = if !look.privacy_allowed {
            tr("仅免确认设备（我的设备）可用", "Only auto-accept devices (My devices)")
        } else if look.privacy_screen {
            tr("断开后先锁屏再移除遮挡", "Locks the Mac before uncovering it")
        } else {
            tr("开启后，Mac 屏幕被遮挡且本机键鼠失效", "Covers the Mac's screens and blocks its input")
        };
        elems.push(MonElem::Text {
            r: rect(pad + px(12), y + px(23), btn_l - px(8), y + px(39)),
            text: pv_sub.into(),
            color: if look.privacy_screen { pal.green_fg } else { pal.text3 },
            center: false,
            font: MonFont::Tiny,
        });
        elems.push(MonElem::Button {
            r: rect(btn_l, btn_t, btn_l + btn_w, btn_t + btn_h),
            radius: btn_h / 2,
            text: btn_txt.into(),
            action: MonAction::TogglePrivacy,
            style: if look.privacy_screen { BtnStyle::Danger } else { BtnStyle::Chip },
            active: !look.privacy_screen && look.privacy_allowed && look.privacy_pending.is_none(),
            disabled: !look.privacy_allowed || look.privacy_pending.is_some(),
            font: MonFont::Tiny,
        });
        if look.privacy_allowed {
            let sw_r = w - pad - px(12);
            let sw_l = sw_r - px(28);
            let rows = [
                (MonAction::ToggleAutoPrivacy, tr("连接此 Mac 时自动开启", "Auto-enable on connect"), look.privacy_auto, false),
                (
                    MonAction::ToggleLockOnDisconnect,
                    if look.privacy_screen {
                        tr("断开后自动锁屏（隐私屏已强制开启）", "Auto-lock on disconnect (forced by privacy)")
                    } else {
                        tr("断开后自动锁屏", "Auto-lock on disconnect")
                    },
                    look.privacy_screen || look.lock_on_disconnect,
                    look.privacy_screen,
                ),
            ];
            let mut ry = y + pv_top_h;
            for (action, label, on, disabled) in rows {
                elems.push(MonElem::Line { l: pad + px(12), r: w - pad - px(12), y: ry });
                elems.push(MonElem::Button {
                    r: rect(pad + px(4), ry, w - pad - px(4), ry + sw_row_h),
                    radius: px(6),
                    text: String::new(),
                    action,
                    style: BtnStyle::Row,
                    active: false,
                    disabled,
                    font: MonFont::Tiny,
                });
                elems.push(MonElem::Text {
                    r: rect(pad + px(12), ry + px(4), sw_l - px(8), ry + sw_row_h - px(4)),
                    text: label.into(),
                    color: if disabled { pal.text3 } else { pal.text2 },
                    center: false,
                    font: MonFont::Small,
                });
                switch(&mut elems, px, pal, sw_r, ry, sw_row_h, on);
                ry += sw_row_h;
            }
        }
        y += pv_h + px(6);
        elems.push(MonElem::Line { l: pad + px(6), r: w - pad - px(6), y });
        y += px(4);
    }

    let rh = px(34);
    for (icon_kind, title, hint, action) in items {
        elems.push(MonElem::Button {
            r: rect(pad, y, w - pad, y + rh),
            radius: px(8),
            text: String::new(),
            action,
            style: BtnStyle::Row,
            active: false,
            disabled: false,
            font: MonFont::Regular,
        });
        elems.push(MonElem::ActionIcon { cx: pad + px(16), cy: y + rh / 2, kind: icon_kind, color: pal.text2 });
        let right_r = if let Some(h) = hint {
            let hw = c.text_width(h, f_xs);
            elems.push(MonElem::Text {
                r: rect(w - pad - px(10) - hw - 2, y, w - pad - px(10), y + rh),
                text: h.into(),
                color: pal.text3,
                center: false,
                font: MonFont::Tiny,
            });
            w - pad - px(10) - hw - px(12)
        } else {
            w - pad - px(10)
        };
        elems.push(MonElem::Text {
            r: rect(pad + px(34), y, right_r, y + rh),
            text: title.into(),
            color: pal.text,
            center: false,
            font: MonFont::Regular,
        });
        y += rh;
    }
    MonLayout { size: (w, y + pad), radius: px(12), elems }
}

/// ··· › Mac 快捷键: click one to send it; the keys to type it here beside it.
fn keys_layout(px: &dyn Fn(i32) -> i32, pal: &Pal) -> MonLayout {
    let mut c = Canvas::offscreen(1, 1, rgb(pal.pop_bg));
    let f_sm = c.font(px(12), false);
    let f_xs = c.font(px(11), false);
    let pad = px(6);
    let note = tr("点按发送到 Mac；右侧是本机键盘的按法", "Click to send; right: the same keys here");
    let mut need_w = px(300).max(pad * 2 + px(24) + c.text_width(note, f_xs));
    for k in SHORTCUTS {
        need_w = need_w.max(pad * 2 + px(16) + c.text_width(k.label(), f_sm) + px(24) + c.text_width(k.pc, f_xs) + px(20));
    }
    let w = need_w.min(px(380));
    let mut elems = Vec::new();
    let mut y = pad;
    sub_header(&mut elems, px, pal, pad, w, &mut y, tr("Mac 快捷键", "Mac shortcuts"), MonAction::MoreBackFromMacKeys);
    section(&mut elems, px, pal, pad, w, &mut y, note);
    let rh = px(30);
    for (i, k) in SHORTCUTS.iter().enumerate() {
        elems.push(MonElem::Button {
            r: rect(pad, y, w - pad, y + rh),
            radius: px(8),
            text: String::new(),
            action: MonAction::SendMacShortcut(i),
            style: BtnStyle::Row,
            active: false,
            disabled: false,
            font: MonFont::Small,
        });
        key_row(&c, f_xs, &mut elems, px, pal, pad, w, y, rh, k.label(), k.pc);
        y += rh;
    }
    MonLayout { size: (w, y + pad), radius: px(12), elems }
}

/// ··· › 使用指南: which key is which on the Mac, this window's shortcuts, tips.
fn guide_layout(px: &dyn Fn(i32) -> i32, pal: &Pal) -> MonLayout {
    let mut c = Canvas::offscreen(1, 1, rgb(pal.pop_bg));
    let f_sm = c.font(px(12), false);
    let f_xs = c.font(px(11), false);
    let pad = px(6);
    let map = mac_keys::key_map();
    use crate::hotkeys::Action;
    let keys = crate::window::viewer_hotkeys();
    let label = |action| keys.get(action).map_or_else(|| tr("已禁用", "Disabled").to_owned(), |h| h.to_string());
    let shortcuts: [(&str, String); 7] = [
        (tr("老板模式", "Boss mode"), label(Action::Boss)),
        (tr("全屏 / 退出全屏", "Toggle fullscreen"), label(Action::Fullscreen)),
        (tr("释放键鼠（切回本机）", "Release mouse & keyboard"), label(Action::Release)),
        (tr("退出游戏鼠标", "Leave game mouse"), tr("长按 Esc", "Hold Esc").to_owned()),
        (tr("退出远程会话", "Close remote session"), label(Action::Quit)),
        (tr("切换远端显示器", "Switch remote display"), "Ctrl+Alt+Shift+←/→/1-9".to_owned()),
        (tr("强制退出应用", "Force Quit"), tr("Ctrl+Alt+Esc 或 End", "Ctrl+Alt+Esc or End").to_owned()),
    ];
    let tips: [&str; 3] = [
        tr("复制粘贴照常按 Ctrl+C / Ctrl+V", "Copy and paste: Ctrl+C / Ctrl+V as usual"),
        tr("全屏：点击顶部白条展开工具栏，可左右拖动", "Fullscreen: click top pill to expand, drag to move"),
        tr("切回本机：窗口模式点窗外；释放后点画面恢复", "Switch back: click outside; click canvas to resume"),
    ];
    let mut need_w = px(324);
    for (label, key) in map.iter() {
        need_w = need_w.max(pad * 2 + px(16) + c.text_width(label, f_sm) + px(16) + c.text_width(key, f_xs) + px(22));
    }
    for (label, key) in &shortcuts {
        need_w = need_w.max(pad * 2 + px(16) + c.text_width(label, f_sm) + px(16) + c.text_width(key, f_xs) + px(22));
    }
    for tip in &tips {
        need_w = need_w.max(pad * 2 + px(24) + c.text_width(tip, f_xs));
    }
    let w = need_w.min(px(380));
    let mut elems = Vec::new();
    let mut y = pad;
    sub_header(&mut elems, px, pal, pad, w, &mut y, tr("使用指南", "User guide"), MonAction::MoreBackFromGuide);

    let rh = px(28);
    section(&mut elems, px, pal, pad, w, &mut y, tr("按键对应（本机 → Mac）", "Keys (here → Mac)"));
    for (pc, mac) in map {
        key_row(&c, f_xs, &mut elems, px, pal, pad, w, y, rh, pc, mac);
        y += rh;
    }
    y += px(4);
    elems.push(MonElem::Line { l: pad + px(6), r: w - pad - px(6), y });
    y += px(8);

    section(&mut elems, px, pal, pad, w, &mut y, tr("常用快捷键", "Shortcuts"));
    for (label, key) in shortcuts {
        key_row(&c, f_xs, &mut elems, px, pal, pad, w, y, rh, label, &key);
        y += rh;
    }
    y += px(4);
    elems.push(MonElem::Line { l: pad + px(6), r: w - pad - px(6), y });
    y += px(8);

    elems.push(MonElem::Text {
        r: rect(pad + px(10), y, w - pad - px(10), y + px(16)),
        text: tr("操作提示", "Tips").into(),
        color: pal.text3,
        center: false,
        font: MonFont::Tiny,
    });
    y += px(18);
    for tip in tips {
        elems.push(MonElem::Text {
            r: rect(pad + px(10), y, w - pad - px(10), y + px(20)),
            text: format!("· {tip}"),
            color: pal.text2,
            center: false,
            font: MonFont::Tiny,
        });
        y += px(20);
    }
    MonLayout { size: (w, y + pad), radius: px(12), elems }
}

/// The card over the picture when the Mac shows no display (lid closed,
/// asleep): nothing to create, so just what to do.
pub(super) fn no_display_card_layout(px: &dyn Fn(i32) -> i32, _look: &Look, pal: &Pal) -> MonLayout {
    let w = px(352);
    let pad = px(22);
    let mut elems = Vec::new();
    let mut y = pad;
    elems.push(MonElem::Text {
        r: rect(pad, y, w - pad, y + px(22)),
        text: tr("对方 Mac 没有可用显示器", "No display available on the Mac").into(),
        color: pal.text,
        center: true,
        font: MonFont::Bold,
    });
    y += px(26);
    elems.push(MonElem::Text {
        r: rect(pad, y, w - pad, y + px(18)),
        text: tr("唤醒 Mac 或接上显示器后即可远程查看", "Wake the Mac or connect a display to continue").into(),
        color: pal.text2,
        center: true,
        font: MonFont::Small,
    });
    y += px(22);
    MonLayout { size: (w, y + pad), radius: px(14), elems }
}
