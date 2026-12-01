//! Output format choice, against device capabilities built by hand.

use cpal::{SampleFormat, SupportedBufferSize, SupportedStreamConfig, SupportedStreamConfigRange};
use playr_core::audio::output::{choose, Plan};
use playr_core::audio::Spec;

const CD: Spec = Spec {
    rate: 44100,
    channels: 2,
};

fn range(format: SampleFormat) -> SupportedStreamConfigRange {
    SupportedStreamConfigRange::new(2, 8000, 192_000, SupportedBufferSize::Unknown, format)
}

fn default(rate: u32, format: SampleFormat) -> SupportedStreamConfig {
    SupportedStreamConfig::new(2, rate, SupportedBufferSize::Unknown, format)
}

fn plan(rate: u32, format: SampleFormat) -> Option<Plan> {
    Some(Plan {
        rate,
        channels: 2,
        format,
    })
}

#[test]
fn an_integer_only_device_still_plays_at_the_source_rate() {
    // Common for `hw:` ALSA devices and USB DACs.
    for f in [SampleFormat::I32, SampleFormat::I24] {
        let got = choose(&[range(f)], Some(default(48000, f)), CD);
        assert_eq!(got, plan(44100, f), "{f:?}");
    }
}

#[test]
fn float_is_preferred_then_the_widest_integer() {
    let all = [
        range(SampleFormat::U16),
        range(SampleFormat::I16),
        range(SampleFormat::I24),
        range(SampleFormat::I32),
        range(SampleFormat::F64),
        range(SampleFormat::F32),
    ];
    let mut offered = all.to_vec();
    for want in [
        SampleFormat::F32,
        SampleFormat::F64,
        SampleFormat::I32,
        SampleFormat::I24,
        SampleFormat::I16,
        SampleFormat::U16,
    ] {
        assert_eq!(choose(&offered, None, CD), plan(44100, want));
        offered.retain(|r| r.sample_format() != want);
    }
}

#[test]
fn a_default_in_an_unusable_format_is_not_chosen() {
    // The source rate is refused, and the default config is 8-bit.
    let ranges = [
        SupportedStreamConfigRange::new(
            2,
            48000,
            48000,
            SupportedBufferSize::Unknown,
            SampleFormat::U8,
        ),
        SupportedStreamConfigRange::new(
            2,
            48000,
            48000,
            SupportedBufferSize::Unknown,
            SampleFormat::I16,
        ),
    ];
    let got = choose(&ranges, Some(default(48000, SampleFormat::U8)), CD);
    assert_eq!(got, plan(48000, SampleFormat::I16));
}

#[test]
fn nothing_usable_is_reported_as_no_plan() {
    let got = choose(
        &[range(SampleFormat::U8)],
        Some(default(48000, SampleFormat::U8)),
        CD,
    );
    assert_eq!(got, None);
}

/// The integer formats give back every 16-bit value, and 24-bit values, as
/// a decoder hands them over: divided by a power of two.
#[test]
fn integer_formats_return_integer_sources_exactly() {
    use playr_core::audio::output::{to_i16, to_i24, to_i32, to_u16};
    for v in i16::MIN..=i16::MAX {
        let s = f32::from(v) / 32_768.0;
        assert_eq!(to_i16(s), v);
        assert_eq!(i32::from(to_u16(s)), i32::from(v) + 32_768);
        assert_eq!(to_i32(s), i32::from(v) << 16);
    }
    for v in (-8_388_608..8_388_608).step_by(997).chain([8_388_607]) {
        let s = v as f32 / 8_388_608.0;
        assert_eq!(to_i24(s), v);
        assert_eq!(to_i32(s), v << 8);
    }
    // Full scale and beyond clip, and NaN is silence.
    assert_eq!((to_i16(1.0), to_i16(-2.0)), (i16::MAX, i16::MIN));
    assert_eq!(to_i24(1.5), 8_388_607);
    assert_eq!(to_i32(1.0), i32::MAX);
    assert_eq!(to_i16(f32::NAN), 0);
    assert_eq!((to_u16(1.0), to_u16(-2.0)), (u16::MAX, 0));
    assert_eq!(to_u16(f32::NAN), 32_768);
}

/// Bit-perfect needs a `hw:` device, no change to any sample, and a format
/// at least as wide as the file.
#[test]
fn bit_perfect_names_what_changes_samples() {
    use playr_core::audio::output::inexact;
    use playr_core::audio::Status;
    let status = Status {
        output_format: Some(SampleFormat::I24),
        ..Default::default()
    };
    let hw = "alsa:hw:CARD=DAC,DEV=0";
    assert!(inexact(hw, &status, 1.0, [0.0; 3], Some(24), false).is_empty());
    assert!(inexact("hw:2,0", &status, 1.0, [0.0; 3], None, false).is_empty());
    assert_eq!(
        inexact("alsa:default", &status, 1.0, [0.0; 3], Some(16), false),
        ["the device is shared, so the system may convert"]
    );
    let changed = Status {
        resampling: true,
        gain_db: Some(-3.0),
        fading: true,
        output_format: Some(SampleFormat::I16),
        ..Default::default()
    };
    assert_eq!(
        inexact(hw, &changed, 0.5, [0.0, 2.0, 0.0], Some(24), true),
        [
            "resampling",
            "ReplayGain",
            "volume below full",
            "EQ",
            "fades",
            "the tape or decks share the output",
            "fewer bits than the file"
        ]
    );
    // ReplayGain on at 0 dB changes nothing.
    let zero = Status {
        gain_db: Some(0.0),
        ..status
    };
    assert!(inexact(hw, &zero, 1.0, [0.0; 3], Some(16), false).is_empty());
}
