#![cfg(target_os = "windows")]

use agent_desktop_core::multi_agent::{
    AgentCursorState, HubResponse, LeaseConfig, hub_pipe_name, parse_hex_rgb,
};
use agent_desktop_windows::multi_cursor::{
    MultiCursorClient, MultiCursorHub, MultiCursorHubConfig, VirtualScreenBounds,
    compute_clamped_pill_rect, idle_opacity, query_virtual_screen_bounds,
    render_multi_cursor_frame,
};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

static TEST_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_pipe(label: &str) -> String {
    let seq = TEST_SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    hub_pipe_name(Some(&format!("t-{label}-{pid}-{seq}")))
}

#[test]
fn three_agents_register_distinct_colors_and_hold_three_windows_in_parallel() {
    let pipe = unique_pipe("parallel3");
    let cfg = MultiCursorHubConfig {
        pipe_name: pipe.clone(),
        enable_overlay: true,
        ..MultiCursorHubConfig::default()
    };

    let hub = MultiCursorHub::start(cfg).expect("hub starts");
    let barrier = Arc::new(Barrier::new(3));
    let mut workers = Vec::new();

    for idx in 0..3u64 {
        let pipe_ref = pipe.clone();
        let barrier_ref = Arc::clone(&barrier);
        workers.push(thread::spawn(move || {
            let mut client = MultiCursorClient::connect(&pipe_ref, Duration::from_secs(2))
                .expect("client connects");
            let agent_id = format!("agent-{}", idx + 1);
            let agent_name = format!("Agent {}", idx + 1);
            let hwnd = 0x10_000 + idx;

            let info = client
                .register(&agent_id, &agent_name, None)
                .expect("register succeeds");

            let state = match idx {
                0 => AgentCursorState::Moving,
                1 => AgentCursorState::Clicking,
                _ => AgentCursorState::Typing,
            };
            client
                .update_cursor(
                    &agent_id,
                    200.0 + (idx as f64) * 260.0,
                    240.0 + (idx as f64) * 80.0,
                    state,
                    Some(hwnd),
                )
                .expect("update_cursor succeeds");

            let resp = client
                .acquire_window_lease(&agent_id, hwnd, Some(3000), Some(500))
                .expect("acquire_window_lease succeeds");
            assert!(matches!(resp, HubResponse::LeaseAcquired { hwnd: h, .. } if h == hwnd));

            // Proves all 3 agents hold their distinct window leases concurrently.
            barrier_ref.wait();

            client
                .release_window_lease(&agent_id, hwnd)
                .expect("release_window_lease succeeds");
            client.unregister(&agent_id).expect("unregister succeeds");

            info.cursor_color
        }));
    }

    let mut colors = HashSet::new();
    for w in workers {
        let color = w.join().expect("worker thread ok");
        assert!(parse_hex_rgb(&color).is_some(), "valid hex color: {color}");
        colors.insert(color);
    }

    assert_eq!(colors.len(), 3, "3 agents must receive 3 distinct colors");
    println!("[PASS] 3 parallel agents assigned distinct colors: {colors:?}");

    hub.stop();
}

#[test]
fn two_agents_contend_same_window_lease_fifo_and_window_busy() {
    let pipe = unique_pipe("samehwnd");
    let cfg = MultiCursorHubConfig {
        pipe_name: pipe.clone(),
        enable_overlay: false,
        lease_config: LeaseConfig {
            default_window_ttl: Duration::from_secs(3),
            default_window_wait_timeout: Duration::from_millis(120),
            default_physical_ttl: Duration::from_millis(500),
            default_physical_wait_timeout: Duration::from_millis(120),
        },
        ..MultiCursorHubConfig::default()
    };

    let hub = MultiCursorHub::start(cfg).expect("hub starts");
    let hwnd = 0xABCD_1234u64;

    let mut c1 = MultiCursorClient::connect(&pipe, Duration::from_secs(2)).expect("c1 connects");
    let mut c2 = MultiCursorClient::connect(&pipe, Duration::from_secs(2)).expect("c2 connects");

    c1.register("agent-alpha", "Alpha", None).expect("reg c1");
    c2.register("agent-beta", "Beta", None).expect("reg c2");

    // Agent 1 acquires the HWND lease.
    let r1 = c1
        .acquire_window_lease("agent-alpha", hwnd, Some(3000), Some(200))
        .expect("c1 acquire");
    assert!(matches!(r1, HubResponse::LeaseAcquired { .. }));

    // Agent 2 tries to acquire the same HWND with a short timeout -> WindowBusy.
    let r2 = c2
        .acquire_window_lease("agent-beta", hwnd, Some(3000), Some(80))
        .expect("c2 acquire call returns response");
    match r2 {
        HubResponse::WindowBusy {
            hwnd: busy_hwnd,
            holder_agent_id,
            remaining_ms,
        } => {
            assert_eq!(busy_hwnd, hwnd);
            assert_eq!(holder_agent_id, "agent-alpha");
            assert!(remaining_ms > 0);
            println!(
                "[PASS] Same-HWND contention returned WindowBusy {{ holder: {holder_agent_id}, remaining_ms: {remaining_ms} }}"
            );
        }
        other => panic!("expected WindowBusy, got {other:?}"),
    }

    // Now test FIFO wakeup: Agent 2 waits while Agent 1 releases after 60ms.
    let pipe_for_c2 = pipe.clone();
    let waiter = thread::spawn(move || {
        let mut c2_wait =
            MultiCursorClient::connect(&pipe_for_c2, Duration::from_secs(2)).expect("c2_wait");
        let t0 = Instant::now();
        let resp = c2_wait
            .acquire_window_lease("agent-beta", hwnd, Some(3000), Some(800))
            .expect("c2 FIFO acquire");
        (resp, t0.elapsed())
    });

    thread::sleep(Duration::from_millis(60));
    c1.release_window_lease("agent-alpha", hwnd)
        .expect("c1 release");

    let (fifo_resp, wait_elapsed) = waiter.join().expect("waiter ok");
    assert!(
        matches!(
            fifo_resp,
            HubResponse::LeaseAcquired {
                ref agent_id,
                ..
            } if agent_id == "agent-beta"
        ),
        "expected agent-beta to acquire lease after release, got {fifo_resp:?}"
    );
    println!("[PASS] FIFO waiter acquired same-HWND lease in {wait_elapsed:?}");

    c2.release_window_lease("agent-beta", hwnd)
        .expect("c2 release");
    hub.stop();
}

#[test]
fn two_agents_serialize_global_physical_input_mutex() {
    let pipe = unique_pipe("physmutex");
    let cfg = MultiCursorHubConfig {
        pipe_name: pipe.clone(),
        enable_overlay: false,
        ..MultiCursorHubConfig::default()
    };

    let hub = MultiCursorHub::start(cfg).expect("hub starts");

    let mut c1 = MultiCursorClient::connect(&pipe, Duration::from_secs(2)).expect("c1 connects");
    let mut c2 = MultiCursorClient::connect(&pipe, Duration::from_secs(2)).expect("c2 connects");

    c1.register("phys-1", "Physical 1", None).expect("reg c1");
    c2.register("phys-2", "Physical 2", None).expect("reg c2");

    let a1 = c1
        .acquire_physical_input("phys-1", Some(1000), Some(100))
        .expect("c1 acquire physical");
    assert!(matches!(a1, HubResponse::PhysicalInputAcquired { .. }));

    let busy = c2
        .acquire_physical_input("phys-2", Some(500), Some(80))
        .expect("c2 acquire physical");
    match busy {
        HubResponse::PhysicalInputBusy {
            holder_agent_id,
            remaining_ms,
        } => {
            assert_eq!(holder_agent_id, "phys-1");
            assert!(remaining_ms > 0);
            println!(
                "[PASS] Global Physical Mutex returned PhysicalInputBusy {{ holder: {holder_agent_id}, remaining_ms: {remaining_ms} }}"
            );
        }
        other => panic!("expected PhysicalInputBusy, got {other:?}"),
    }

    c1.release_physical_input("phys-1")
        .expect("c1 release physical");

    let a2 = c2
        .acquire_physical_input("phys-2", Some(500), Some(200))
        .expect("c2 acquire after release");
    assert!(matches!(
        a2,
        HubResponse::PhysicalInputAcquired { ref agent_id, .. } if agent_id == "phys-2"
    ));

    c2.release_physical_input("phys-2")
        .expect("c2 release physical");
    hub.stop();
}

#[test]
fn ttl_auto_cleanup_evicts_ghost_cursor_and_releases_orphaned_lease() {
    let pipe = unique_pipe("ttlclean");
    let cfg = MultiCursorHubConfig {
        pipe_name: pipe.clone(),
        agent_ttl: Duration::from_millis(140),
        enable_overlay: false,
        ..MultiCursorHubConfig::default()
    };

    let hub = MultiCursorHub::start(cfg).expect("hub starts");
    let hwnd = 0x5555u64;

    {
        let mut ghost =
            MultiCursorClient::connect(&pipe, Duration::from_secs(2)).expect("ghost connects");
        ghost
            .register("ghost-agent", "Ghost", None)
            .expect("ghost register");
        let r = ghost
            .acquire_window_lease("ghost-agent", hwnd, Some(5000), Some(100))
            .expect("ghost lease");
        assert!(matches!(r, HubResponse::LeaseAcquired { .. }));
        // Drop client without unregistering or releasing lease.
    }

    assert_eq!(hub.active_agents().len(), 1);
    assert_eq!(
        hub.current_window_holder(hwnd).as_deref(),
        Some("ghost-agent")
    );

    // Wait for TTL reaper to evict ghost-agent and release its orphaned lease.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if hub.active_agents().is_empty() && hub.current_window_holder(hwnd).is_none() {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }

    assert!(
        hub.active_agents().is_empty(),
        "ghost cursor must be evicted by TTL"
    );
    assert_eq!(
        hub.current_window_holder(hwnd),
        None,
        "orphaned window lease must be released when ghost agent expires"
    );

    let mut fresh =
        MultiCursorClient::connect(&pipe, Duration::from_secs(2)).expect("fresh connects");
    fresh.register("fresh-agent", "Fresh", None).expect("reg");
    let acquired = fresh
        .acquire_window_lease("fresh-agent", hwnd, Some(2000), Some(100))
        .expect("fresh acquires reclaimed hwnd");
    assert!(matches!(acquired, HubResponse::LeaseAcquired { .. }));
    println!("[PASS] TTL reaper evicted ghost agent and released its orphaned HWND lease");

    hub.stop();
}

#[test]
fn named_pipe_hub_roundtrip_latency_benchmark() {
    let pipe = unique_pipe("bench");
    let cfg = MultiCursorHubConfig {
        pipe_name: pipe.clone(),
        enable_overlay: false,
        ..MultiCursorHubConfig::default()
    };

    let hub = MultiCursorHub::start(cfg).expect("hub starts");
    let mut client =
        MultiCursorClient::connect(&pipe, Duration::from_secs(2)).expect("bench client connects");

    client
        .register("bench-agent", "Bench", Some("#2563EB".to_owned()))
        .expect("register");

    const ITERATIONS: usize = 200;
    let mut samples_us = Vec::with_capacity(ITERATIONS);

    for i in 0..ITERATIONS {
        let t0 = Instant::now();
        let _ = client
            .update_cursor(
                "bench-agent",
                100.0 + (i as f64),
                200.0 + (i as f64) * 0.5,
                AgentCursorState::Moving,
                Some(0x9999),
            )
            .expect("update_cursor");
        samples_us.push(t0.elapsed().as_micros() as u64);
    }

    samples_us.sort_unstable();
    let min_us = samples_us[0];
    let p50_us = samples_us[ITERATIONS / 2];
    let p95_us = samples_us[(ITERATIONS * 95) / 100];
    let max_us = samples_us[ITERATIONS - 1];
    let avg_us = samples_us.iter().sum::<u64>() / (ITERATIONS as u64);

    println!(
        "[BENCH] Named Pipe Hub UpdateCursor RTT ({ITERATIONS} iters): min={min_us}us avg={avg_us}us p50={p50_us}us p95={p95_us}us max={max_us}us"
    );
    assert!(p95_us < 25_000, "p95 RTT should stay well below 25ms");

    hub.stop();
}

#[test]
fn multi_cursor_overlay_rendering_edge_clamp_and_idle_fade() {
    // Verify multi-monitor virtual screen (including negative left monitor origin).
    let virtual_bounds = VirtualScreenBounds {
        x: -1920,
        y: 0,
        width: 3840,
        height: 1080,
    };

    // Pill near far-right/bottom edge must clamp cleanly inside virtual_bounds.
    let pill = compute_clamped_pill_rect(1915.0, 1075.0, 120, 22, virtual_bounds);
    assert!(pill.x >= virtual_bounds.x);
    assert!(pill.y >= virtual_bounds.y);
    assert!(pill.x + pill.width <= virtual_bounds.x + virtual_bounds.width);
    assert!(pill.y + pill.height <= virtual_bounds.y + virtual_bounds.height);

    // Idle opacity fades smoothly after grace period.
    assert!((idle_opacity(AgentCursorState::Moving, 5000) - 1.0).abs() < f64::EPSILON);
    assert!((idle_opacity(AgentCursorState::Idle, 500) - 1.0).abs() < f64::EPSILON);
    let faded = idle_opacity(AgentCursorState::Idle, 4000);
    assert!((0.25..0.5).contains(&faded));

    // Render 3 cursors simultaneously onto one premultiplied BGRA surface.
    let live_bounds = query_virtual_screen_bounds();
    assert!(live_bounds.width > 0 && live_bounds.height > 0);

    let pipe = unique_pipe("render");
    let cfg = MultiCursorHubConfig {
        pipe_name: pipe.clone(),
        enable_overlay: false,
        ..MultiCursorHubConfig::default()
    };
    let hub = MultiCursorHub::start(cfg).expect("hub starts");

    let mut c = MultiCursorClient::connect(&pipe, Duration::from_secs(2)).expect("connect");
    c.register("r1", "Researcher", None).expect("reg 1");
    c.register("r2", "Coder", None).expect("reg 2");
    c.register("r3", "Tester", None).expect("reg 3");

    c.update_cursor("r1", 120.0, 140.0, AgentCursorState::Clicking, None)
        .expect("u1");
    c.update_cursor("r2", 340.0, 220.0, AgentCursorState::Typing, None)
        .expect("u2");
    c.update_cursor("r3", 520.0, 180.0, AgentCursorState::WaitingLease, None)
        .expect("u3");

    let agents = c.list_agents().expect("list_agents");
    assert_eq!(agents.len(), 3);

    let frame = render_multi_cursor_frame(&agents, live_bounds, 240);
    assert!(frame.width > 400 && frame.height > 100);
    let opaque_pixels = frame.pixels.iter().filter(|&&p| (p >> 24) > 0).count();
    assert!(
        opaque_pixels > 500,
        "expected rendered multi-cursor pixels, got {opaque_pixels}"
    );
    println!(
        "[PASS] Rendered 3 simultaneous cursors into {}x{} premultiplied BGRA surface ({opaque_pixels} non-transparent pixels); live virtual screen={}x{} at ({},{})",
        frame.width, frame.height, live_bounds.width, live_bounds.height, live_bounds.x, live_bounds.y
    );

    hub.stop();
}
