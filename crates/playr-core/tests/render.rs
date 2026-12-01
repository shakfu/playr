//! The realtime callback, against a ring filled by hand.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use playr_core::audio::bus::Bus;
use playr_core::audio::eq::Eq;
use playr_core::audio::meter::Meter;
use playr_core::audio::output::{render, Shared};

/// Renders `out.len()` samples of stereo from `consumer`.
fn callback(
    out: &mut [f32],
    consumer: &mut rtrb::Consumer<f32>,
    shared: &Shared,
    meter: &mut Meter,
) {
    render(
        out,
        consumer,
        &mut Bus::idle(),
        shared,
        &mut Eq::new(8000, 2),
        meter,
        2,
        |v| v,
    );
}

#[test]
fn an_underrun_plays_the_whole_frames_held_then_silence() {
    let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(64);
    let shared = Shared::new();
    let mut meter = Meter::new(8000, 2);
    for s in [0.1, -0.1, 0.2, -0.2, 0.3, -0.3] {
        producer.push(s).unwrap();
    }
    let mut out = [9.0f32; 10];
    callback(&mut out, &mut consumer, &shared, &mut meter);
    assert_eq!(out, [0.1, -0.1, 0.2, -0.2, 0.3, -0.3, 0.0, 0.0, 0.0, 0.0]);
    assert_eq!(shared.frames_out.load(Ordering::Relaxed), 3);
}

#[test]
fn priming_plays_silence_and_leaves_the_ring_for_later() {
    let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(64);
    let shared = Shared::new();
    let mut meter = Meter::new(8000, 2);
    for s in [0.1, -0.1, 0.2, -0.2] {
        producer.push(s).unwrap();
    }
    shared.priming.store(true, Ordering::Relaxed);
    let mut out = [9.0f32; 4];
    callback(&mut out, &mut consumer, &shared, &mut meter);
    assert_eq!(out, [0.0; 4]);
    assert_eq!(shared.frames_out.load(Ordering::Relaxed), 0);

    shared.priming.store(false, Ordering::Relaxed);
    callback(&mut out, &mut consumer, &shared, &mut meter);
    assert_eq!(out, [0.1, -0.1, 0.2, -0.2]);
    assert_eq!(shared.frames_out.load(Ordering::Relaxed), 2);
}

#[test]
fn frames_pushed_during_a_callback_keep_their_channels() {
    // A race, so several rounds: on code that splits frames, one round fails
    // most of the time.
    for _ in 0..5 {
        pushed_during_callbacks();
    }
}

/// Whole frames arrive while callbacks run on an often empty ring, as at the
/// start of a track or after a seek. Frame k is (k, -k), so a frame split
/// across the channels shows as a left sample that is not positive.
fn pushed_during_callbacks() {
    let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(4096);
    let done = Arc::new(AtomicBool::new(false));
    let pushing = {
        let done = done.clone();
        std::thread::spawn(move || {
            for k in 1..=20_000 {
                let v = k as f32 / 32_768.0;
                // Committed whole, as the engine commits whole frames.
                let mut chunk = loop {
                    match producer.write_chunk(2) {
                        Ok(chunk) => break chunk,
                        Err(_) => std::thread::yield_now(),
                    }
                };
                let (a, _) = chunk.as_mut_slices();
                a.copy_from_slice(&[v, -v]);
                chunk.commit_all();
                if k % 7 == 0 {
                    std::thread::yield_now();
                }
            }
            done.store(true, Ordering::Relaxed);
        })
    };
    let shared = Shared::new();
    let mut meter = Meter::new(8000, 2);
    let mut out = [0.0f32; 16];
    let mut frames = 0;
    while !done.load(Ordering::Relaxed) || !consumer.is_empty() {
        callback(&mut out, &mut consumer, &shared, &mut meter);
        for f in out.as_chunks::<2>().0.iter().filter(|f| **f != [0.0, 0.0]) {
            assert!(f[0] > 0.0 && f[1] == -f[0], "a split frame: {f:?}");
            frames += 1;
        }
    }
    pushing.join().unwrap();
    assert_eq!(frames, 20_000);
}

#[test]
fn the_callback_applies_the_tone_control_the_player_sets() {
    use playr_core::audio::eq::Band;
    let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(64);
    let shared = Shared::new();
    shared.eq.set(Band::Treble, -12.0);
    let (mut eq, mut meter) = (Eq::new(8000, 2), Meter::new(8000, 2));
    // The highest frequency 8 kHz holds, in both channels.
    for f in 0..32 {
        let v = if f % 2 == 0 { 0.5 } else { -0.5 };
        producer.push(v).unwrap();
        producer.push(v).unwrap();
    }
    let mut out = [0.0f32; 64];
    render(
        &mut out,
        &mut consumer,
        &mut Bus::idle(),
        &shared,
        &mut eq,
        &mut meter,
        2,
        |v| v,
    );
    let last = out[62].abs();
    assert!(last < 0.3, "{last}");
}

/// A volume change ramps across one callback, so it does not step, and
/// holds from the next.
#[test]
fn a_volume_change_ramps_across_a_callback() {
    let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(64);
    let shared = Shared::new();
    let mut meter = Meter::new(8000, 2);
    for _ in 0..16 {
        producer.push(1.0).unwrap();
    }
    shared.set_volume(0.2);
    let mut out = [0.0f32; 8];
    callback(&mut out, &mut consumer, &shared, &mut meter);
    // Four frames from 1 to 0.2: both channels of a frame alike.
    let want = [0.8, 0.6, 0.4, 0.2];
    for (frame, w) in out.chunks(2).zip(want) {
        assert!(frame.iter().all(|s| (s - w).abs() < 1e-6), "{out:?}");
    }
    callback(&mut out, &mut consumer, &shared, &mut meter);
    assert!(out.iter().all(|s| (s - 0.2).abs() < 1e-6), "{out:?}");
}

/// A faded pause ramps one call down to silence and leaves the rest of the
/// ring; the resume ramps one call back up from it.
#[test]
fn a_faded_pause_ramps_down_and_the_resume_ramps_up() {
    let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(64);
    let shared = Shared::new();
    let mut meter = Meter::new(8000, 2);
    for _ in 0..24 {
        producer.push(0.5).unwrap();
    }
    shared.fade.store(true, Ordering::Relaxed);
    shared.paused.store(true, Ordering::Relaxed);
    let mut out = [9.0f32; 8];
    callback(&mut out, &mut consumer, &shared, &mut meter);
    // Four frames from 0.5 down: each frame lower, the last silent.
    assert_eq!(out, [0.375, 0.375, 0.25, 0.25, 0.125, 0.125, 0.0, 0.0]);

    callback(&mut out, &mut consumer, &shared, &mut meter);
    assert_eq!(out, [0.0; 8]);
    assert_eq!(shared.frames_out.load(Ordering::Relaxed), 4);

    shared.paused.store(false, Ordering::Relaxed);
    callback(&mut out, &mut consumer, &shared, &mut meter);
    assert_eq!(out, [0.125, 0.125, 0.25, 0.25, 0.375, 0.375, 0.5, 0.5]);
    callback(&mut out, &mut consumer, &shared, &mut meter);
    assert_eq!(out, [0.5; 8]);
}

/// After a faded pause, a play without the fade, as a one-shot's, starts at
/// the volume: the one-shot's own fades are sample-exact.
#[test]
fn a_hard_play_after_a_faded_pause_starts_at_the_volume() {
    let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(64);
    let shared = Shared::new();
    let mut meter = Meter::new(8000, 2);
    for _ in 0..24 {
        producer.push(0.5).unwrap();
    }
    shared.fade.store(true, Ordering::Relaxed);
    shared.paused.store(true, Ordering::Relaxed);
    let mut out = [9.0f32; 8];
    callback(&mut out, &mut consumer, &shared, &mut meter);
    callback(&mut out, &mut consumer, &shared, &mut meter);
    assert_eq!(out, [0.0; 8]);

    shared.fade.store(false, Ordering::Relaxed);
    shared.paused.store(false, Ordering::Relaxed);
    callback(&mut out, &mut consumer, &shared, &mut meter);
    assert_eq!(out, [0.5; 8]);
}

/// A pause without the fade, as a cued track's, cuts at once and keeps the
/// level, so the play that follows starts at full scale.
#[test]
fn a_hard_pause_cuts_and_plays_on_at_the_volume() {
    let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(64);
    let shared = Shared::new();
    let mut meter = Meter::new(8000, 2);
    for _ in 0..8 {
        producer.push(0.5).unwrap();
    }
    shared.paused.store(true, Ordering::Relaxed);
    let mut out = [9.0f32; 8];
    callback(&mut out, &mut consumer, &shared, &mut meter);
    assert_eq!(out, [0.0; 8]);
    shared.paused.store(false, Ordering::Relaxed);
    callback(&mut out, &mut consumer, &shared, &mut meter);
    assert_eq!(out, [0.5; 8]);
}
