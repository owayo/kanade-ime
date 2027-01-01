//! A synthetic candidate fixture for visual checks, without an input host or IPC.
#[cfg(target_os = "macos")]
#[path = "../src/native/candidates.rs"]
mod candidates;

#[cfg(target_os = "macos")]
fn main() {
    use kanade_ipc::{CandidateItem, CandidatePage};
    use objc2::{MainThreadMarker, MainThreadOnly, rc::autoreleasepool, sel};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSMenu, NSMenuItem,
        NSPanel, NSWindowStyleMask,
    };
    use objc2_foundation::{NSPoint, NSRect, NSString};
    autoreleasepool(|_| {
        let mtm = MainThreadMarker::new().expect("main thread");
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        let menu = NSMenu::new(mtm);
        let app_item = NSMenuItem::new(mtm);
        let app_menu = NSMenu::new(mtm);
        let quit = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str("終了"),
                Some(sel!(terminate:)),
                &NSString::from_str("q"),
            )
        };
        app_menu.addItem(&quit);
        app_item.setSubmenu(Some(&app_menu));
        menu.addItem(&app_item);
        app.setMainMenu(Some(&menu));
        let large = std::env::args().any(|arg| arg == "--large")
            || std::env::var_os("KANADE_PREVIEW_LARGE").is_some();
        let page = CandidatePage {
            items: [
                ("日本語", "文脈"),
                ("にほんご", "ひらがな"),
                ("ニホンゴ", "カタカナ"),
                ("nihongo", "アルファベット"),
                ("入力", ""),
                ("学習語", "学習した語"),
                ("ProjectName", "プロジェクトの語"),
                (
                    "長い変換候補が表示領域を超える場合の省略表示も確認します",
                    "",
                ),
                ("候補", ""),
            ]
            .into_iter()
            .enumerate()
            .map(|(i, (value, annotation))| CandidateItem {
                value: value.into(),
                reading: "このよみはひょうじしない".into(),
                annotation: annotation.into(),
                ai_recommended: i == 0,
                number: i as u32 + 1,
                ..Default::default()
            })
            .collect(),
            total: 14,
            font_size: if large { 40.0 } else { 16.0 },
            footer: "このふったーもひょうじしない".into(),
            ..Default::default()
        };
        if std::env::args().any(|arg| arg == "--bench") {
            benchmark(&page, mtm);
            return;
        }
        let content = candidates::Content::new(&page, None, mtm);
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            NSRect::new(NSPoint::new(400.0, 300.0), content.size),
            NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
            NSBackingStoreType::Buffered,
            false,
        );
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setTitle(&NSString::from_str("Kanade 候補表示の確認"));
        panel.setContentView(Some(&content.view));
        panel.makeKeyAndOrderFront(None);
        app.run();
    });
}

// Run on a logged-in Mac with cargo run --release -p kanade-imk --example candidates -- --bench.
// The control forces the current renderer to rebuild. Timings exclude IPC and host caret queries.
#[cfg(target_os = "macos")]
fn benchmark(page: &kanade_ipc::CandidatePage, mtm: objc2::MainThreadMarker) {
    use objc2::{
        MainThreadOnly,
        rc::{Weak, autoreleasepool},
    };
    use objc2_app_kit::{NSBackingStoreType, NSButton, NSPanel, NSView, NSWindowStyleMask};
    use objc2_foundation::{NSPoint, NSRect};
    use std::time::{Duration, Instant};

    candidates::check(mtm);
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        NSRect::default(),
        NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered,
        false,
    );
    unsafe { panel.setReleasedWhenClosed(false) };
    for reuse in [false, true] {
        let mut slot = None;
        let mut views: Vec<Weak<NSView>> = Vec::new();
        let mut buttons = 0;
        let mut layout = Duration::ZERO;
        let mut display = Vec::new();
        let mut current = page.clone();
        // Mount once, then make 100 round trips. Drain AppKit temporaries after each event.
        for step in 0..=200 {
            autoreleasepool(|_| {
                let previous = current.clone();
                current.selected = step % 2;
                let old = (reuse && step != 0).then_some(&previous);
                let start = Instant::now();
                let size = candidates::present(&mut slot, &panel, old, &current, None, mtm);
                let elapsed = start.elapsed();
                panel.setFrame_display(NSRect::new(NSPoint::new(400.0, 300.0), size), true);
                panel.orderFrontRegardless();
                if step != 0 {
                    display.push(start.elapsed());
                    layout += elapsed;
                }

                let content = slot.as_ref().unwrap();
                let children = content.view.subviews();
                let count = children.len() + 1;
                let previous_start = views.len().checked_sub(count);
                for index in 0..count {
                    let view = if index == 0 {
                        content.view.clone()
                    } else {
                        children.objectAtIndex(index - 1)
                    };
                    if let Some(offset) = previous_start
                        && views[offset + index]
                            .load()
                            .is_some_and(|old| std::ptr::eq(&*old, &*view))
                    {
                        continue;
                    }
                    views.push(Weak::new(&view));
                    if step != 0 && view.downcast::<NSButton>().is_ok() {
                        buttons += 1;
                    }
                }
            });
        }
        autoreleasepool(|_| candidates::hide(&mut slot, &panel));
        let retained = views.iter().filter(|view| view.load().is_some()).count();
        display.sort_unstable();
        let p95 = display[display.len() * 95 / 100 - 1];
        let mode = if reuse { "reuse" } else { "forced-rebuild" };
        println!(
            "{mode} moves={} buttons={buttons} layout_total_us={} display_p95_ns={} views_after_hide={retained}",
            display.len(),
            layout.as_micros(),
            p95.as_nanos()
        );
        assert_eq!(
            buttons,
            if reuse {
                0
            } else {
                display.len() * page.items.len()
            }
        );
    }

    let mut slot = None;
    candidates::present(&mut slot, &panel, None, page, None, mtm);
    let detached = slot.as_ref().unwrap().view.clone();
    let mut next = page.clone();
    next.start = 9;
    next.selected = 9;
    next.items.truncate(5);
    candidates::present(&mut slot, &panel, Some(page), &next, None, mtm);
    assert!(detached.window().is_none());
    assert_eq!(
        slot.as_ref().unwrap().view.subviews().len(),
        next.items.len() + 2
    );
    candidates::hide(&mut slot, &panel);
    assert!(slot.is_none());
}

#[cfg(not(target_os = "macos"))]
fn main() {}
