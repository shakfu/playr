//! Marks written as an Audacity label track or a cue sheet.

use std::path::Path;
use std::time::Duration;

use playr_core::labels::{audacity, cue, MarkFile};

fn marks() -> Vec<(Duration, Option<String>)> {
    vec![
        (Duration::from_millis(1500), Some("break".into())),
        (Duration::from_millis(62_040), None),
        (Duration::from_secs(90), Some("solo\tout \"loud\"".into())),
    ]
}

#[test]
fn audacity_labels_are_points_a_line_each() {
    assert_eq!(
        audacity(&marks()),
        "1.500000\t1.500000\tbreak\n\
         62.040000\t62.040000\t\n\
         90.000000\t90.000000\tsolo out \"loud\"\n"
    );
    assert_eq!(audacity(&[]), "");
}

/// A track from the start comes first when no mark is at 0; times are in
/// cue frames of 1/75 s, and a mark without a label is titled by number.
#[test]
fn a_cue_sheet_starts_a_track_at_each_mark() {
    let (sheet, left_out) = cue(Path::new("/m/set \"live\".flac"), &marks());
    assert_eq!(left_out, 0);
    assert_eq!(
        sheet,
        "FILE \"/m/set 'live'.flac\" WAVE\n\
         \x20 TRACK 01 AUDIO\n    TITLE \"Track 01\"\n    INDEX 01 00:00:00\n\
         \x20 TRACK 02 AUDIO\n    TITLE \"break\"\n    INDEX 01 00:01:37\n\
         \x20 TRACK 03 AUDIO\n    TITLE \"Track 03\"\n    INDEX 01 01:02:03\n\
         \x20 TRACK 04 AUDIO\n    TITLE \"solo out 'loud'\"\n    INDEX 01 01:30:00\n"
    );
    let (at_zero, _) = cue(
        Path::new("a.mp3"),
        &[(Duration::ZERO, Some("intro".into()))],
    );
    assert_eq!(
        at_zero,
        "FILE \"a.mp3\" MP3\n  TRACK 01 AUDIO\n    TITLE \"intro\"\n    INDEX 01 00:00:00\n"
    );
}

/// A cue sheet numbers 99 tracks at most; the marks past them are counted.
#[test]
fn a_cue_sheet_stops_at_track_99() {
    let marks: Vec<_> = (1..=100).map(|s| (Duration::from_secs(s), None)).collect();
    let (sheet, left_out) = cue(Path::new("a.wav"), &marks);
    // The track from the start, then 98 of the 100 marks.
    assert_eq!(left_out, 2);
    assert!(sheet.contains("TRACK 99 AUDIO"));
    assert!(!sheet.contains("TRACK 100"));
}

/// The `\\?\` prefix of a Windows canonical path, which the library stores,
/// is left out of the sheet, as other players may not read it.
#[test]
fn a_cue_sheet_names_a_windows_file_without_the_verbatim_prefix() {
    let (sheet, _) = cue(Path::new(r"\\?\C:\m\a.flac"), &[]);
    assert!(sheet.starts_with(r#"FILE "C:\m\a.flac" WAVE"#), "{sheet}");
}

/// Two tracks of one name in different folders export to different files;
/// one track always to the same, as the FNV-1a hash of its path fixes.
#[test]
fn a_mark_file_is_named_by_the_track_and_its_whole_path() {
    let a = MarkFile::Audacity.file_name(Path::new("/m/one/set.flac"));
    let b = MarkFile::Audacity.file_name(Path::new("/m/two/set.flac"));
    assert_ne!(a, b);
    assert_eq!(
        a,
        MarkFile::Audacity.file_name(Path::new("/m/one/set.flac"))
    );
    assert!(a.starts_with("set-") && a.ends_with("-labels.txt"), "{a}");
    assert_eq!(MarkFile::Cue.file_name(Path::new("")), "slice-811c9dc5.cue");
}
