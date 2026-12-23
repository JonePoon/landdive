#![cfg(target_os = "linux")]
//! No host input. Start a disposable X server with its own cookie and empty home.
use anyhow::{Result, ensure};
use clap::Parser;
use landdive::{backend::Backend, options::Options, protocol::Trace, session};
use serde_json::json;
use std::{env, process::Command, time::Duration};
use x11rb::{
    connection::Connection,
    protocol::{Event, randr::ConnectionExt as _, xproto::*},
    wrapper::ConnectionExt as _,
};

#[test]
fn private_x11_capture_input_and_layout_change() -> Result<()> {
    if env::var_os("FREEFALL_PRIVATE_X11").is_none() {
        let Some(xvfb_run) = landdive::options::executable("xvfb-run") else {
            eprintln!("Skipping X11 check, install Xvfb to exercise input");
            return Ok(());
        };
        let dir = tempfile::tempdir()?;
        let mut cmd = Command::new(xvfb_run);
        cmd.args(["-a", "-s", "-screen 0 1280x720x24 -nolisten tcp"])
            .arg(env::current_exe()?)
            .args([
                "--exact",
                "private_x11_capture_input_and_layout_change",
                "--nocapture",
            ])
            .env_clear()
            .env(
                "PATH",
                env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
            )
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .env("XDG_SESSION_TYPE", "x11")
            .env("FREEFALL_PRIVATE_X11", "1");
        for key in ["LD_LIBRARY_PATH", "FONTCONFIG_FILE"] {
            if let Some(val) = env::var_os(key) {
                cmd.env(key, val);
            }
        }
        let status = cmd.status()?;
        ensure!(status.success(), "Private X11 test failed: {status}");
        return Ok(());
    }
    ensure!(
        env::var("XAUTHORITY")?.contains("/xvfb-run.") && env::var("DISPLAY")?.starts_with(':'),
        "Refusing to inject input outside xvfb-run"
    );
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(exercise())
}

async fn safety_event(
    peer: &session::Peer,
    observer: &mut tokio::sync::mpsc::UnboundedReceiver<session::SessionEvent>,
    event: serde_json::Value,
    expected: &str,
) -> Result<()> {
    peer.incoming
        .send(json!({"kind":"dc_recv","raw":event.to_string()}))
        .await?;
    while let Some(event) = observer.recv().await {
        if let session::SessionEvent::Status { text, .. } = event {
            assert_eq!(text, expected);
            return Ok(());
        }
    }
    anyhow::bail!("Missing safety status")
}

async fn exercise() -> Result<()> {
    let (conn, index) = x11rb::connect(None)?;
    let screen = &conn.setup().roots[index];
    assert_eq!(
        (screen.width_in_pixels, screen.height_in_pixels),
        (1280, 720)
    );
    let root = screen.root;
    let id = conn.generate_id()?;
    let attrs = CreateWindowAux::new()
        .background_pixel(0x2050d0)
        .event_mask(EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::KEY_PRESS);
    conn.create_window(
        0,
        id,
        root,
        0,
        0,
        1280,
        720,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &attrs,
    )?
    .check()?;
    conn.map_window(id)?.check()?;
    let pointer = || conn.query_pointer(root).unwrap().reply().unwrap();
    let held = || pointer().mask.contains(KeyButMask::BUTTON1);
    let press_events = || -> Result<Vec<(u8, i16, i16)>> {
        let mut presses = Vec::new();
        while let Some(event) = conn.poll_for_event()? {
            if let Event::ButtonPress(e) = event {
                presses.push((e.detail, e.root_x, e.root_y));
            }
        }
        Ok(presses)
    };
    let mut opts = Options::parse_from([
        "freefall",
        "--mode",
        "linux",
        "--display",
        "all",
        "--no-wake-word",
        "--no-overlay",
    ]);
    let mut backend = Backend::open(&opts).await?;
    assert!(!backend.screen.ink);
    let child = conn.generate_id()?;
    conn.create_window(
        0,
        child,
        id,
        0,
        0,
        80,
        70,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &attrs,
    )?
    .check()?;
    conn.map_window(child)?.check()?;
    conn.set_input_focus(InputFocus::PARENT, child, x11rb::CURRENT_TIME)?
        .check()?;
    conn.change_property8(
        PropMode::REPLACE,
        id,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        b"\0freefall-bar\0",
    )?
    .check()?;
    let text = json!({"type":"computer.text", "text":"hello"});
    for cmd in [
        &text,
        &json!({"type":"computer.press","key":"enter"}),
        &json!({"type":"computer.click","x":15,"y":10}),
    ] {
        let err = backend.execute(cmd).await.unwrap_err();
        assert!(err.to_string().contains("protected"), "{err:#}");
    }
    let key_events = || -> Result<usize> {
        let mut count = 0;
        conn.get_input_focus()?.reply()?;
        while let Some(event) = conn.poll_for_event()? {
            assert!(!matches!(event, Event::ButtonPress(_)));
            count += usize::from(matches!(event, Event::KeyPress(_)));
        }
        Ok(count)
    };
    assert_eq!(key_events()?, 0);
    conn.delete_property(id, AtomEnum::WM_CLASS.into())?
        .check()?;
    backend.execute(&text).await?;
    assert!(key_events()? >= 5);
    conn.destroy_window(child)?.check()?;
    let pixels = image::load_from_memory(&backend.capture.jpeg().await?)?.into_rgb8();
    assert_eq!(pixels.dimensions(), (1280, 720));
    let p = pixels.get_pixel(620, 340);
    assert!(p[2] > 200 && p[0] < 40 && (75..85).contains(&p[1]));
    backend
        .execute(&json!({"type":"computer.move","x":125,"y":130}))
        .await?;
    backend
        .execute(&json!({"type":"computer.click","x":{"relative":20},"y":{"relative":-10}}))
        .await?;
    backend
        .execute(&json!({"type":"computer.scroll","x":230,"y":345,"dy":-40}))
        .await?;
    backend
        .execute(&json!({"type":"computer.scroll","x":230,"y":345,"dx":-40}))
        .await?;
    assert_eq!(
        press_events()?,
        [(1, 145, 120), (5, 230, 345), (7, 230, 345)]
    );
    backend
        .execute(&json!({"type":"computer.drag","from":{"x":200,"y":250},"to":{"x":500,"y":350}}))
        .await?;
    assert_eq!(press_events()?, [(1, 200, 250)]);
    assert_eq!((pointer().root_x, pointer().root_y), (500, 350));
    assert!(!held());
    for cmd in [
        json!({"type":"computer.drag","from":{"x":120,"y":110},"to":{}}),
        json!({"type":"computer.drag","from":{"x":120,"y":110},"to":{"x":2000,"y":120}}),
        json!({"type":"computer.click"}),
        json!({"type":"computer.scroll","x":2000,"y":300,"dy":40}),
    ] {
        assert!(backend.execute(&cmd).await.is_err());
    }
    assert!(press_events()?.is_empty());
    backend
        .execute(&json!({"type":"computer.hold","button":"left","x":100,"y":110}))
        .await?;
    assert!(held());
    assert!(
        backend
            .execute(&json!({"type":"computer.move","x":-1}))
            .await
            .is_err()
    );
    assert!(!held());
    backend.reset().await?;

    opts.set_overlay(true);
    opts.bar = true;
    let mut live = Backend::open(&opts).await?;
    let prepared = live.screen.prepare_session(&opts, &live.capture).await?;
    assert!(
        prepared["context"]
            .as_str()
            .is_some_and(|text| text.contains("@label ")),
        "X11 bar session context should document @label"
    );
    // Send actual text1 commands to the bar renderer. Even a reply at a bad
    // point must result in one bounded, click-through, non-activating window.
    conn.set_input_focus(InputFocus::PARENT, id, x11rb::CURRENT_TIME)?
        .check()?;
    let replies = || -> Result<Vec<Window>> {
        let mut windows = Vec::new();
        for window in conn.query_tree(root)?.reply()?.children {
            if conn
                .get_property(false, window, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 64)?
                .reply()?
                .value
                == b"Freefall reply"
                && conn.get_window_attributes(window)?.reply()?.map_state == MapState::VIEWABLE
            {
                windows.push(window);
            }
        }
        Ok(windows)
    };
    // An unprefixed text1 inside a pen box belongs to the drawing. A later
    // floating reply must leave its glyphs visible on the desktop.
    live.execute(&json!({"type":"computer.ink","tool":"pen","size":4,
        "points":["80,400","360,400","360,500","80,500","80,400"]}))
        .await?;
    live.execute(
        &json!({"type":"computer.ink","tool":"text1","color":"white",
        "points":["105,420"],"text":"Review"}),
    )
    .await?;
    assert!(
        replies()?.is_empty(),
        "Diagram label was sent to the reply window"
    );
    for point in ["2100,900", "815,344"] {
        live.execute(&json!({"type":"computer.ink","tool":"text1","points":[point],"size":60,"text":"This is a full reply. ".repeat(12)})).await?;
        let captions = replies()?;
        assert_eq!(captions.len(), 1);
        let card = conn.get_geometry(captions[0])?.reply()?;
        assert!(card.x >= 0 && card.y >= 0 && card.width <= 496 && card.height <= 284);
        assert!(card.x as u16 + card.width <= 1280 && card.y as u16 + card.height <= 720);
        let shape = x11rb::protocol::shape::get_rectangles(
            &conn,
            captions[0],
            x11rb::protocol::shape::SK::INPUT,
        )?
        .reply()?;
        assert!(shape.rectangles.is_empty());
        assert_eq!(conn.get_input_focus()?.reply()?.focus, id);
    }
    let interior = conn
        .get_image(ImageFormat::Z_PIXMAP, root, 90, 410, 260, 80, u32::MAX)?
        .reply()?;
    assert!(
        interior
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[..3].iter().all(|&c| c > 150)),
        "Missing text inside the box after a reply"
    );
    // Exercise the same wire events as a live session, without credentials.
    let read_caption = || -> Result<Vec<u8>> {
        let captions = replies()?;
        assert_eq!(captions.len(), 1);
        assert_eq!(conn.get_input_focus()?.reply()?.focus, id);
        let shape = x11rb::protocol::shape::get_rectangles(
            &conn,
            captions[0],
            x11rb::protocol::shape::SK::INPUT,
        )?
        .reply()?;
        assert!(shape.rectangles.is_empty());
        // The old status banner was centered just below the top edge.
        let top = conn
            .get_image(ImageFormat::Z_PIXMAP, root, 640, 36, 1, 1, u32::MAX)?
            .reply()?;
        assert_eq!(&top.data[..3], &[0xd0, 0x50, 0x20]);
        let g = conn.get_geometry(captions[0])?.reply()?;
        Ok(conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                root,
                g.x,
                g.y,
                g.width,
                g.height,
                u32::MAX,
            )?
            .reply()?
            .data)
    };
    let before = read_caption()?;
    // Erasing a diagram box and its label must remove its glyphs without
    // dismissing the active floating reply window.
    live.execute(&json!({"type":"computer.ink","tool":"eraser","size":120,"points":[[220,450]]}))
        .await?;
    assert!(
        read_caption()? == before,
        "Erasing a diagram label dismissed the floating reply"
    );
    let erased = conn
        .get_image(ImageFormat::Z_PIXMAP, root, 160, 420, 120, 60, u32::MAX)?
        .reply()?;
    assert!(
        !erased
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[..3].iter().all(|&c| c > 150)),
        "Diagram label glyphs remained after erasure"
    );
    let trace = Trace::default();
    let (session, events, mut peer) = session::pair(&opts, &trace, &live.capture);
    let (tx, mut observer) = tokio::sync::mpsc::unbounded_channel();
    let driver = async {
        peer.incoming
            .send(json!({"kind":"dc_recv","raw":json!({"type":"session.created"}).to_string()}))
            .await?;
        while let Some(packet) = peer.outgoing.recv().await {
            if let session::Packet::Frame(_, delivery) = packet {
                delivery
                    .transmit(async { Ok::<_, anyhow::Error>(()) })
                    .await?;
                break;
            }
        }
        peer.incoming
            .send(json!({
                "kind": "dc_recv",
                "raw": json!({
                    "type": "computer.commands",
                    "updates": [{
                        "op": "ready",
                        "command_id": "cmd-label",
                        "command": {
                            "type": "computer.ink",
                            "tool": "text1",
                            "color": "white",
                            "points": [[120, 120]],
                            "text": "@label Callout"
                        }
                    }]
                })
                .to_string()
            }))
            .await?;
        let mut saw_callout = false;
        while let Some(event) = observer.recv().await {
            if let session::SessionEvent::Reply(text) = event {
                assert_eq!(text, "Callout");
                saw_callout = true;
                break;
            }
        }
        assert!(
            saw_callout,
            "Missing stripped SessionEvent::Reply for @label"
        );
        assert!(
            read_caption()? == before,
            "Explicit @label callout should not replace the floating reply"
        );
        let start = json!({"type":"computer.safety.started"});
        safety_event(&peer, &mut observer, start.clone(), "Safety check…").await?;
        let checking = read_caption()?;
        assert!(checking != before);
        safety_event(
            &peer,
            &mut observer,
            json!({"type":"computer.safety.finished","outcome":"allowed"}),
            "",
        )
        .await?;
        assert!(
            read_caption()? == before,
            "Successful check lost the original reply"
        );
        safety_event(&peer, &mut observer, start, "Safety check…").await?;
        let denied = json!({
            "type": "computer.safety.finished",
            "outcome": "blocked",
            "explanation": "Sample action requires review",
        });
        safety_event(
            &peer,
            &mut observer,
            denied,
            "Blocked: Sample action requires review",
        )
        .await?;
        let blocked = read_caption()?;
        assert!(blocked != checking && blocked != before);
        peer.incoming.send(json!({"kind":"dc_closed"})).await?;
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(session.with_observer(tx).run(&mut live, events), driver)
    })
    .await??;
    live.execute(&json!({"type":"annotations.clear"})).await?;
    assert!(replies()?.is_empty());
    live.execute(
        &json!({"type":"computer.ink","points":[[300,100],[600,100]],"size":12,"color":"red"}),
    )
    .await?;
    let pixel = || {
        conn.get_image(ImageFormat::Z_PIXMAP, root, 400, 100, 1, 1, u32::MAX)
            .unwrap()
            .reply()
            .unwrap()
            .data
    };
    assert!(pixel()[2] > 200);
    live.execute(&json!({"type":"computer.drag","from":{"x":200,"y":210}}))
        .await?;
    assert!(held());
    let trace = Trace::default();
    let (session, events, mut peer) = session::pair(&opts, &trace, &live.capture);
    let change = async {
        let Some(session::Packet::Frame(_, _delivery)) = peer.outgoing.recv().await else {
            panic!("no frame")
        };
        // Change the primary marker while delivery is stalled. Even reverting
        // the change must not make a stale backend valid again.
        let output = conn.randr_get_monitors(root, true)?.reply()?.monitors[0].outputs[0];
        conn.randr_set_output_primary(root, output)?.check()?;
        tokio::time::sleep(Duration::from_secs(2)).await;
        anyhow::bail!("layout change was ignored")
    };
    let err = tokio::select! {
        result=session.run(&mut live,events)=>result,
        result=change=>result,
    }
    .unwrap_err();
    live.reset().await?;
    assert!(err.to_string().contains("layout changed"), "{err:#}");
    assert!(!held());
    assert_eq!(&pixel()[..3], &[0xd0, 0x50, 0x20]);
    conn.randr_set_output_primary(root, 0u32)?.check()?;
    assert!(live.capture.jpeg().await.is_err());
    assert!(
        live.execute(&json!({"type":"computer.click","x":50,"y":60}))
            .await
            .is_err()
    );
    Ok(())
}
