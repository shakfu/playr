//! `:` command parsing, completion and history, and the key map.

use std::time::Duration;

use playr_app::action::{Action, Key, Keymap};
use playr_app::command::{completions, line, parse, CommandLine, History, COMMANDS, HISTORY_LEN};
use playr_app::View::{self, Library, Playlists, Sampler, Selection};
use playr_core::audio::Mode;
use playr_core::gain::ReplayGain;

fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(s)
}

/// Parses `line` as typed in the library view.
fn lib(line: &str) -> Result<Action, String> {
    parse(line, Library)
}

#[test]
fn commands_without_arguments() {
    for (line, action) in [
        ("quit", Action::Quit),
        ("q", Action::Quit),
        ("help", Action::CommandHelp),
        ("keys", Action::Help),
        ("next-view", Action::NextView),
        ("first", Action::CursorFirst),
        ("last", Action::CursorLast),
        ("play", Action::Activate),
        ("search", Action::StartSearch),
        ("pause", Action::TogglePause),
        ("next", Action::Next),
        ("prev", Action::Prev),
        ("stop", Action::Stop),
        ("unmark", Action::UndoMark),
        ("delmarks", Action::ClearMarks),
        ("next-mark", Action::NextMark),
        ("prev-mark", Action::PrevMark),
        ("  mark  ", Action::Mark),
        ("save", Action::StartSave),
    ] {
        assert_eq!(lib(line), Ok(action), "{line:?}");
    }
    assert_eq!(lib("pause now"), Err(":pause takes no arguments".into()));
}

#[test]
fn view_commands_work_only_in_their_view() {
    for (view, line, action) in [
        (Library, "toggle", Action::Add),
        (Playlists, "delete", Action::DeletePlaylist),
        (Playlists, "rename", Action::StartRename),
        (Playlists, "rename  dawn ", Action::RenameTo("dawn".into())),
    ] {
        assert_eq!(parse(line, view), Ok(action), "{line:?}");
        for other in View::ALL.into_iter().filter(|v| *v != view) {
            let name = line.split_whitespace().next().unwrap();
            let there = format!("{view:?}").to_lowercase();
            assert_eq!(
                parse(line, other),
                Err(format!(":{name} works in the {there} view")),
                "{line:?} in {other:?}"
            );
        }
    }
    // The library and the loop library each clear their search.
    for view in [Library, View::Loops] {
        assert_eq!(parse("search-clear", view), Ok(Action::ClearSearch));
    }
    assert_eq!(
        parse("search-clear", Playlists),
        Err(":search-clear works in the library and loops views".into())
    );
    // The selection and the queue share their editing commands.
    for (line, selection, queue) in [
        ("remove", Action::Remove, Action::Remove),
        ("move +2", Action::MoveTrack(2), Action::MoveTrack(2)),
        ("clear", Action::ClearSelection, Action::ClearQueue),
    ] {
        assert_eq!(parse(line, Selection), Ok(selection), "{line:?}");
        assert_eq!(parse(line, View::Queue), Ok(queue), "{line:?}");
        let name = line.split_whitespace().next().unwrap();
        // The sampler's `move` and `remove` act on its selection.
        let views = match name {
            "clear" => "selection and queue",
            "remove" => "selection, queue, loops and sampler",
            _ => "selection, queue and sampler",
        };
        assert_eq!(
            parse(line, Library),
            Err(format!(":{name} works in the {views} views"))
        );
    }
    assert_eq!(parse("add", Playlists), Ok(Action::Add));
    assert_eq!(parse("add", View::Queue), Ok(Action::Add));
    // A prefix that matches nothing here names the views it would work in,
    // though several views list it.
    assert_eq!(
        parse("rem", Library),
        Err(":remove works in the selection, queue, loops and sampler views".into())
    );
    // Typed in full, a command from another view is not taken as a prefix of one here.
    assert_eq!(
        parse("clear", Library),
        Err(":clear works in the selection and queue views".into())
    );
    assert_eq!(parse("search-c", Library), Ok(Action::ClearSearch));
    assert_eq!(parse("cl", Selection), Ok(Action::ClearSelection));
    assert_eq!(
        parse("move 2", Selection),
        Err("usage: :move +N | -N".into())
    );
}

#[test]
fn the_queue_takes_the_selection_s_command_names_and_its_old_ones() {
    for (action, name, old) in [
        (Action::Remove, "remove", "dequeue"),
        (Action::MoveTrack(-1), "move -1", "reorder -1"),
        (Action::ClearQueue, "clear", "queue-clear"),
    ] {
        assert_eq!(line(&action, Some(View::Queue)), name);
        assert_eq!(parse(old, View::Queue), Ok(action), "{old:?}");
    }
    assert_eq!(
        lib("enqueue"),
        Ok(Action::Enqueue(false)),
        "enqueue works in every view"
    );
    assert_eq!(lib("enqueue next"), Ok(Action::Enqueue(true)));
    assert!(lib("enqueue later").is_err());
    // `:q` still quits: the queue's command is not called `queue`.
    assert_eq!(lib("q"), Ok(Action::Quit));
}

#[test]
fn a_unique_prefix_names_a_command_and_an_ambiguous_one_lists_the_choices() {
    assert_eq!(lib("vol 40"), Ok(Action::SetVolume(0.4)));
    assert_eq!(lib("playl late"), Ok(Action::PlayPlaylist("late".into())));
    assert_eq!(
        lib("pl"),
        Err("ambiguous command pl: play, playlist".into())
    );
    assert_eq!(
        lib("s"),
        Err(
            "ambiguous command s: search, save, save-search, sql, scan, sort, stop, seek, speed, slice-edges, slice, search-clear"
                .into()
        )
    );
    // Only the commands usable here count: here `move-t` names a command
    // usable elsewhere.
    assert_eq!(
        lib("move-t"),
        Err(":move-to works in the sampler view".into())
    );
    assert_eq!(
        parse("move-t 0:02", Sampler),
        Ok(Action::MoveSelectedTo(std::time::Duration::from_secs(2)))
    );
    assert_eq!(lib("frobnicate"), Err("unknown command: frobnicate".into()));
    assert!(lib("").is_err());
}

#[test]
fn every_command_parses_in_its_views_and_names_only_itself() {
    for c in COMMANDS {
        let views = match c.view {
            Some(v) => vec![v],
            None => View::ALL.to_vec(),
        };
        for view in views {
            let result = parse(c.name, view);
            assert!(
                !matches!(&result, Err(e) if e.starts_with("unknown") || e.starts_with("ambiguous") || e.contains("works in")),
                ":{} in {view:?} did not resolve: {result:?}",
                c.name
            );
        }
    }
}

#[test]
fn nudge_snap_and_range_parse_in_the_sampler_and_round_trip() {
    use playr_app::action::Nudge;
    let s = |line: &str| parse(line, View::Sampler);
    assert_eq!(s("nudge +1"), Ok(Action::Nudge(Nudge::Columns(1))));
    assert_eq!(s("nudge 3"), Ok(Action::Nudge(Nudge::Columns(3))));
    assert_eq!(s("nudge -10%"), Ok(Action::Nudge(Nudge::Percent(-10))));
    assert_eq!(s("snap"), Ok(Action::Snap(None)));
    assert_eq!(s("snap off"), Ok(Action::Snap(Some(false))));
    assert_eq!(s("fit"), Ok(Action::Fit(None)));
    assert_eq!(s("fit on"), Ok(Action::Fit(Some(true))));
    assert_eq!(s("in"), Ok(Action::RangeIn(None)));
    assert_eq!(s("out"), Ok(Action::RangeOut(None)));
    assert_eq!(s("in 2"), Ok(Action::RangeIn(Some(secs(2.0)))));
    assert_eq!(s("out 1:01"), Ok(Action::RangeOut(Some(secs(61.0)))));
    assert_eq!(
        s("zoom 12"),
        Ok(Action::Zoom(playr_app::action::Zoom::To(12)))
    );
    assert_eq!(s("range"), Ok(Action::SetRange(None)));
    assert_eq!(s("loop"), Ok(Action::Loop(None)));
    assert_eq!(s("loop off"), Ok(Action::Loop(Some(false))));
    // Either order; the range is kept start first.
    assert_eq!(
        s("range 2.25 1:01"),
        Ok(Action::SetRange(Some((secs(2.25), secs(61.0)))))
    );
    for bad in [
        "nudge 0",
        "nudge +",
        "nudge x%",
        "snap maybe",
        "fit range",
        "range 1",
        "in x",
        "zoom 1.5",
        "loop 9",
    ] {
        assert!(s(bad).is_err(), "{bad:?} parsed");
    }
    assert_eq!(s("range 1 1"), Err("the range is empty".into()));
    assert!(lib("nudge +1").unwrap_err().contains("sampler view"));
    for text in [
        "nudge +4",
        "nudge -10%",
        "snap on",
        "fit off",
        "range 1.5 2.25",
        "in",
        "out",
        "in 1.5",
        "out 2.25",
        "zoom 12",
        "range",
        "loop on",
        "edge end",
        "select-edge start",
        "move -3",
        "move +10%",
        "onset",
        "remove",
        "deselect",
        "select 90",
        "select-slice 90",
        "move-to 90",
    ] {
        let action = s(text).unwrap();
        assert_eq!(line(&action, Some(View::Sampler)), text);
    }
    assert_eq!(
        completions("snap o", View::Sampler, &[], &Vec::new, true),
        ["snap on", "snap off"]
    );
    assert_eq!(
        completions("fit o", View::Sampler, &[], &Vec::new, true),
        ["fit on", "fit off"]
    );
}

#[test]
fn convert_completes_an_export_name_after_the_format() {
    let exports = || vec!["Amen Break".to_string(), "amen".into(), "think".into()];
    assert_eq!(
        completions("convert sf2 ", View::Library, &[], &exports, true),
        [
            "convert sf2 Amen Break",
            "convert sf2 amen",
            "convert sf2 think"
        ]
    );
    // Any case, and a name with a space completes whole.
    assert_eq!(
        completions("convert sf2 AM", View::Sampler, &[], &exports, true),
        ["convert sf2 Amen Break", "convert sf2 amen"]
    );
    assert!(completions("convert sf2 x", View::Library, &[], &exports, true).is_empty());
    // The format first, with no directory read for it.
    let unread = || -> Vec<String> { panic!("exports read before a format") };
    assert_eq!(
        completions("convert s", View::Library, &[], &unread, true),
        [
            "convert s2400",
            "convert sf2",
            "convert sp404mk2",
            "convert sxt"
        ]
    );
    assert!(completions("convert sf2 ", View::Library, &[], &exports, false).is_empty());
}

#[test]
fn convert_takes_a_format_name_in_any_view() {
    assert_eq!(lib("convert sf2"), Ok(Action::Convert("sf2".into(), None)));
    // Any name ConvertWithMoss may know, not only the ones offered.
    assert_eq!(
        parse("convert opxy", View::Sampler),
        Ok(Action::Convert("opxy".into(), None))
    );
    // It names a directory, so nothing that could leave the export's.
    for text in ["convert", "convert ../up", "convert a/b", "convert SF2"] {
        let error = lib(text).unwrap_err();
        assert!(error.contains("1010music, ableton"), "{text}: {error}");
    }
    assert_eq!(
        line(&Action::Convert("bento".into(), None), None),
        "convert bento"
    );
    // Then an earlier export: a name under the samples directory, or a path,
    // which may hold spaces.
    for (text, export) in [
        ("convert sf2 amen", "amen"),
        (
            "convert sf2 /music/my samples/amen",
            "/music/my samples/amen",
        ),
    ] {
        let action = Action::Convert("sf2".into(), Some(export.into()));
        assert_eq!(lib(text), Ok(action.clone()), "{text}");
        assert_eq!(line(&action, None), text);
    }
    // Typed while the extension is off, it is found by its full name only,
    // which the session answers with how to enable it; no prefix finds it
    // and no error names it.
    let typed = |line, extensions| playr_app::command::parse_typed(line, View::Library, extensions);
    assert_eq!(
        typed("convert sf2", false),
        Ok(Action::Convert("sf2".into(), None))
    );
    assert_eq!(
        typed("conv sf2", false),
        Err("unknown command: conv".into())
    );
    assert_eq!(
        typed("conv sf2", true),
        Ok(Action::Convert("sf2".into(), None))
    );
    // Off, `co` still means columns; on, it could be either.
    assert_eq!(typed("co", false), Err("usage: :columns NAME...".into()));
    assert_eq!(
        typed("co", true),
        Err("ambiguous command co: columns, convert".into())
    );

    // An extension's command is completed only once it is enabled.
    assert!(completions("convert ", View::Library, &[], &Vec::new, false).is_empty());
    assert!(completions("conv", View::Library, &[], &Vec::new, false).is_empty());
    assert_eq!(
        completions("conv", View::Library, &[], &Vec::new, true),
        ["convert"]
    );
    let listed = |extensions| {
        playr_app::command::command_rows(extensions)
            .iter()
            .any(|(usage, _)| usage == ":convert FORMAT [EXPORT]")
    };
    assert!(listed(true) && !listed(false));
    assert_eq!(
        completions("convert ", View::Library, &[], &Vec::new, true),
        [
            "convert 1010music",
            "convert ableton",
            "convert bento",
            "convert deluge",
            "convert distingex",
            "convert emulti",
            "convert exs24",
            "convert mc707",
            "convert mpc",
            "convert nki",
            "convert opxy",
            "convert renoise",
            "convert s2400",
            "convert sf2",
            "convert sp404mk2",
            "convert sxt"
        ]
    );
}

#[test]
fn slice_edges_takes_a_choice_or_its_prefix_in_any_view() {
    use playr_core::samples::Edges;
    assert_eq!(
        lib("slice-edges zero"),
        Ok(Action::SetSliceEdges(Edges::Zero))
    );
    assert_eq!(
        parse("slice-edges f", View::Sampler),
        Ok(Action::SetSliceEdges(Edges::Fade))
    );
    assert!(lib("slice-edges").is_err());
    assert!(lib("slice-edges soft").is_err());
    assert_eq!(
        line(&Action::SetSliceEdges(Edges::Exact), None),
        "slice-edges exact"
    );
    assert_eq!(
        completions("slice-edges ", View::Library, &[], &Vec::new, true),
        ["slice-edges exact", "slice-edges zero", "slice-edges fade"]
    );
}

#[test]
fn loop_takes_a_slot_to_recall_save_or_clear() {
    use playr_app::action::SlotOp;
    let s = |line: &str| parse(line, View::Sampler);
    assert_eq!(s("loop 1"), Ok(Action::LoopSlot(1, SlotOp::Use)));
    assert_eq!(s("loop 8 save"), Ok(Action::LoopSlot(8, SlotOp::Save)));
    assert_eq!(s("loop 3 clear"), Ok(Action::LoopSlot(3, SlotOp::Clear)));
    assert_eq!(s("loop on"), Ok(Action::Loop(Some(true))));
    for bad in ["loop 0", "loop 9", "loop 1 keep", "loop x"] {
        assert!(s(bad).is_err(), "{bad:?} parsed");
    }
    for text in ["loop 2", "loop 2 save", "loop 2 clear"] {
        assert_eq!(line(&s(text).unwrap(), Some(View::Sampler)), text);
    }
    assert!(lib("loop 1").unwrap_err().contains("sampler view"));
    // Only stopping a loop works outside the sampler.
    assert_eq!(lib("loop off"), Ok(Action::Loop(Some(false))));
    for text in ["loop", "loop on"] {
        assert!(lib(text).unwrap_err().contains("sampler view"), "{text}");
    }
    assert_eq!(
        completions("loop ", View::Library, &[], &Vec::new, true),
        ["loop off"]
    );
    assert_eq!(
        completions("loop ", View::Sampler, &[], &Vec::new, true),
        ["loop on", "loop off"]
    );
    assert_eq!(
        completions("loo", View::Sampler, &[], &Vec::new, true),
        ["loop", "loops"]
    );
    assert_eq!(s("loops clear"), Ok(Action::ClearLoops));
    assert!(s("loops").is_err() && s("loops 1").is_err());
    assert_eq!(
        line(&Action::ClearLoops, Some(View::Sampler)),
        "loops clear"
    );
    assert_eq!(
        completions("loops ", View::Sampler, &[], &Vec::new, true),
        ["loops clear"]
    );
}

#[test]
fn restart_parses_in_any_view_and_round_trips() {
    assert_eq!(lib("restart"), Ok(Action::Restart));
    assert_eq!(parse("restart", View::Sampler), Ok(Action::Restart));
    assert!(lib("restart 1").is_err());
    assert_eq!(line(&Action::Restart, None), "restart");
}

#[test]
fn the_cursor_moves_by_a_count_of_rows() {
    assert_eq!(lib("down"), Ok(Action::Cursor(1)));
    assert_eq!(lib("down 10"), Ok(Action::Cursor(10)));
    assert_eq!(lib("up"), Ok(Action::Cursor(-1)));
    assert_eq!(lib("up 3"), Ok(Action::Cursor(-3)));
    for bad in ["down 0", "down -2", "up x"] {
        assert!(lib(bad).is_err(), "{bad:?} parsed");
    }
}

#[test]
fn seek_takes_a_time_or_a_signed_offset() {
    assert_eq!(lib("seek 90"), Ok(Action::SeekTo(secs(90.0))));
    assert_eq!(lib("seek 1:23"), Ok(Action::SeekTo(secs(83.0))));
    assert_eq!(lib("seek 1:02:03"), Ok(Action::SeekTo(secs(3723.0))));
    assert_eq!(lib("seek 0:01.5"), Ok(Action::SeekTo(secs(1.5))));
    assert_eq!(lib("seek +10"), Ok(Action::SeekBy(10)));
    assert_eq!(lib("seek -1:30"), Ok(Action::SeekBy(-90)));
    for bad in [
        "seek",
        "seek abc",
        "seek 1::2",
        "seek 1:2:3:4",
        "seek :30",
        "seek -x",
    ] {
        assert!(lib(bad).is_err(), "{bad:?} parsed");
    }
    assert_eq!(lib("seek"), Err("usage: :seek TIME | +TIME | -TIME".into()));
}

#[test]
fn huge_times_are_refused_not_panicked_on() {
    let times = ["1e30", "18446744073709551615:00", "1e19", "+1e30", "604801"];
    let commands = [
        "seek",
        "mark",
        "stop in",
        "range",
        "in",
        "out",
        "scrub",
        "select",
        "move-to",
        "tape window",
        "dj a seek",
    ];
    for view in View::ALL {
        for command in commands {
            for time in times {
                let line = format!("{command} {time}");
                let parsed = std::panic::catch_unwind(|| parse(&line, view));
                assert!(parsed.is_ok(), "{line:?} panicked in {view:?}");
            }
        }
    }
    assert!(lib("seek 1e30").is_err());
    assert!(lib("seek 604801").is_err());
    assert_eq!(lib("seek 604800"), Ok(Action::SeekTo(secs(604_800.0))));
}

#[test]
fn volume_is_a_percentage_or_a_signed_change() {
    assert_eq!(lib("volume 100"), Ok(Action::SetVolume(1.0)));
    assert_eq!(lib("volume 0"), Ok(Action::SetVolume(0.0)));
    assert_eq!(lib("volume +10"), Ok(Action::VolumeBy(0.1)));
    assert_eq!(lib("volume -25"), Ok(Action::VolumeBy(-0.25)));
    assert_eq!(lib("volume =60"), Ok(Action::SetVolume(0.6)));
    assert_eq!(lib("volume 101"), Err("volume is 0 to 100".into()));
    assert_eq!(lib("volume =-5"), Err("volume is 0 to 100".into()));
    assert!(lib("volume loud").is_err());
    assert!(lib("volume =").is_err());
}

#[test]
fn eq_names_a_band_and_a_sign_makes_it_relative() {
    use playr_core::audio::eq::Band;
    assert_eq!(lib("eq bass =3"), Ok(Action::SetEq(Band::Bass, 3.0)));
    assert_eq!(
        lib("eq treble =-4.5"),
        Ok(Action::SetEq(Band::Treble, -4.5))
    );
    assert_eq!(lib("eq mid +2"), Ok(Action::EqBy(Band::Mid, 2.0)));
    assert_eq!(lib("eq b -1"), Ok(Action::EqBy(Band::Bass, -1.0)));
    assert_eq!(lib("eq flat"), Ok(Action::FlatEq));
    assert_eq!(lib("eq bypass"), Ok(Action::BypassEq));
    assert_eq!(lib("preview"), Ok(Action::Preview));
    use playr_core::labels::MarkFile;
    assert_eq!(
        lib("mark-export cue"),
        Ok(Action::ExportMarks(MarkFile::Cue))
    );
    assert_eq!(
        lib("mark-export a"),
        Ok(Action::ExportMarks(MarkFile::Audacity))
    );
    assert!(lib("mark-export").is_err());
    for action in [
        Action::Label("big break".into()),
        Action::Label(String::new()),
        Action::StartLabel,
    ] {
        let text = line(&action, Some(View::Sampler));
        assert_eq!(parse(&text, View::Sampler), Ok(action), "{text}");
    }
    assert_eq!(line(&Action::Preview, None), "preview");
    assert!(lib("eq bypass 3").is_err());
    assert_eq!(lib("eq bass =13"), Err("eq is -12 to 12 dB".into()));
    // Unsigned sets, as for :volume and :speed.
    assert_eq!(lib("eq bass 3"), Ok(Action::SetEq(Band::Bass, 3.0)));
    assert_eq!(lib("eq bass 13"), Err("eq is -12 to 12 dB".into()));
    assert!(lib("eq bass").is_err());
    assert!(lib("eq bass =").is_err());
    assert!(lib("eq loud +1").is_err());
    assert!(lib("eq bass =x").is_err());
    assert!(lib("eq").is_err());
    for action in [
        Action::SetEq(Band::Mid, -2.5),
        Action::EqBy(Band::Treble, -1.0),
        Action::EqBy(Band::Bass, 0.5),
        Action::FlatEq,
        Action::BypassEq,
    ] {
        let text = line(&action, None);
        assert_eq!(lib(&text), Ok(action), "{text}");
    }
}

#[test]
fn speed_is_semitones_or_cents_and_a_sign_makes_it_relative() {
    // Actions count in cents, 100 a semitone.
    assert_eq!(lib("speed 3"), Ok(Action::SetSpeed(300)));
    assert_eq!(lib("speed 0"), Ok(Action::SetSpeed(0)));
    assert_eq!(lib("speed +1"), Ok(Action::SpeedBy(100)));
    assert_eq!(lib("speed -12"), Ok(Action::SpeedBy(-1200)));
    assert_eq!(lib("speed =-3"), Ok(Action::SetSpeed(-300)));
    assert_eq!(lib("speed =3"), Ok(Action::SetSpeed(300)));
    assert_eq!(lib("speed +50c"), Ok(Action::SpeedBy(50)));
    assert_eq!(lib("speed -5c"), Ok(Action::SpeedBy(-5)));
    assert_eq!(lib("speed =-250c"), Ok(Action::SetSpeed(-250)));
    assert_eq!(lib("speed 1.5"), Ok(Action::SetSpeed(150)));
    assert_eq!(lib("speed 0.125"), Ok(Action::SetSpeed(13)));
    assert_eq!(lib("speed 13"), Err("speed is -12 to 12 semitones".into()));
    assert_eq!(
        lib("speed 1201c"),
        Err("speed is -12 to 12 semitones".into())
    );
    assert_eq!(
        lib("speed =-13"),
        Err("speed is -12 to 12 semitones".into())
    );
    for bad in [
        "speed",
        "speed +x",
        "speed +25",
        "speed +2401c",
        "speed 1.5c",
        "speed c",
        "speed =",
        "speed =--3",
        "speed nan",
    ] {
        assert!(lib(bad).is_err(), "{bad:?} parsed");
    }
    for action in [
        Action::SpeedBy(100),
        Action::SpeedBy(-50),
        Action::SetSpeed(-300),
        Action::SetSpeed(1150),
        Action::SetSpeed(0),
    ] {
        let text = line(&action, None);
        assert_eq!(lib(&text), Ok(action), "{text}");
    }
}

#[test]
fn fade_takes_seconds_or_off() {
    assert_eq!(lib("fade 2"), Ok(Action::Fade(secs(2.0))));
    assert_eq!(lib("fade 0.5"), Ok(Action::Fade(secs(0.5))));
    assert_eq!(lib("fade off"), Ok(Action::Fade(Duration::ZERO)));
    assert_eq!(lib("crossfade 2"), Ok(Action::Crossfade(secs(2.0))));
    assert_eq!(lib("crossfade off"), Ok(Action::Crossfade(Duration::ZERO)));
    assert!(lib("crossfade 11").is_err());
    for bad in ["fade", "fade 11", "fade -1", "fade x"] {
        assert!(lib(bad).is_err(), "{bad:?} parsed");
    }
    for action in [Action::Fade(secs(1.5)), Action::Fade(Duration::ZERO)] {
        let text = line(&action, None);
        assert_eq!(lib(&text), Ok(action), "{text}");
    }
}

#[test]
fn interp_names_a_kernel_or_toggles() {
    use playr_dsp::Interp;
    assert_eq!(lib("interp"), Ok(Action::Interp(None)));
    assert_eq!(lib("interp sinc"), Ok(Action::Interp(Some(Interp::Sinc))));
    assert_eq!(lib("interp h"), Ok(Action::Interp(Some(Interp::Hermite))));
    assert!(lib("interp linear").is_err());
    for action in [Action::Interp(None), Action::Interp(Some(Interp::Hermite))] {
        let text = line(&action, None);
        assert_eq!(lib(&text), Ok(action), "{text}");
    }
}

#[test]
fn tempo_takes_a_bpm() {
    assert_eq!(lib("tempo 128"), Ok(Action::Tempo(128.0)));
    assert_eq!(lib("tempo 92.5"), Ok(Action::Tempo(92.5)));
    for bad in ["tempo", "tempo 0", "tempo -3", "tempo fast", "tempo inf"] {
        assert!(lib(bad).is_err(), "{bad:?} parsed");
    }
    let text = line(&Action::Tempo(92.5), None);
    assert_eq!(lib(&text), Ok(Action::Tempo(92.5)), "{text}");
}

#[test]
fn analyze_takes_a_directory_or_none() {
    assert_eq!(lib("analyze"), Ok(Action::Analyze(None)));
    assert_eq!(
        lib("analyze ~/music"),
        Ok(Action::Analyze(Some(
            std::env::home_dir().unwrap().join("music")
        )))
    );
}

#[test]
fn replaygain_takes_a_setting_or_its_prefix() {
    assert_eq!(
        lib("replaygain au"),
        Ok(Action::SetReplayGain(ReplayGain::Auto))
    );
    assert_eq!(
        lib("replaygain off"),
        Ok(Action::SetReplayGain(ReplayGain::Off))
    );
    assert_eq!(
        lib("replaygain a"),
        Err("ambiguous replaygain a: album, auto".into())
    );
    assert!(lib("replaygain").is_err());
    assert_eq!(
        completions("replaygain a", Library, &[], &Vec::new, true),
        vec![
            "replaygain album".to_string(),
            "replaygain auto".to_string()
        ]
    );
}

#[test]
fn mode_and_view_take_a_name_or_its_prefix() {
    assert_eq!(lib("mode shuf"), Ok(Action::SetMode(Mode::Shuffle)));
    // `repeat` is a whole name, so it is not ambiguous with `repeat-one`.
    assert_eq!(lib("mode repeat"), Ok(Action::SetMode(Mode::Repeat)));
    assert_eq!(lib("mode repeat one"), Ok(Action::SetMode(Mode::RepeatOne)));
    assert_eq!(lib("mode Repeat-One"), Ok(Action::SetMode(Mode::RepeatOne)));
    assert_eq!(lib("mode +"), Ok(Action::CycleMode(true)));
    assert_eq!(lib("mode -"), Ok(Action::CycleMode(false)));
    assert_eq!(
        lib("mode rep"),
        Err("ambiguous mode rep: repeat, repeat-one".into())
    );
    assert_eq!(lib("view sel"), Ok(Action::ShowView(Selection)));
    assert_eq!(lib("view p"), Ok(Action::ShowView(Playlists)));
    assert_eq!(lib("view q"), Ok(Action::ShowView(View::Queue)));
    assert_eq!(lib("view t"), Ok(Action::ShowView(View::Tape)));
    assert_eq!(lib("view mix"), Ok(Action::ShowView(View::Mix)));
    assert_eq!(line(&Action::ShowView(View::Dj), None), "view dj");
    assert_eq!(
        lib("view nope"),
        Err("views: library, queue, selection, playlists, sampler, loops, tape, dj, mix".into())
    );
    assert_eq!(
        lib("mode"),
        Err("modes: normal, shuffle, repeat, repeat-one".into())
    );
}

#[test]
fn names_and_queries_keep_their_spaces() {
    assert_eq!(
        lib("save late night"),
        Ok(Action::SaveAs("late night".into()))
    );
    assert_eq!(
        lib("save \"late night\""),
        Ok(Action::SaveAs("late night".into()))
    );
    assert_eq!(
        lib("playlist late night"),
        Ok(Action::PlayPlaylist("late night".into()))
    );
    // Quotes in a search are phrase syntax, so they stay.
    assert_eq!(
        lib("search artist:\"bill evans\""),
        Ok(Action::Search("artist:\"bill evans\"".into()))
    );
    assert!(lib("playlist").is_err());
    assert_eq!(lib("mark 1:00"), Ok(Action::MarkAt(secs(60.0))));
}

#[test]
fn completion_offers_commands_usable_here_then_their_arguments() {
    let playlists = ["Late Night".to_string(), "dawn".to_string()];
    let usable = |view: View| {
        COMMANDS
            .iter()
            .filter(|c| c.view.is_none_or(|v| v == view))
            .count()
    };
    assert_eq!(
        completions("p", Library, &playlists, &Vec::new, true),
        ["play", "playlist", "prune", "preview", "pause", "prev", "pick"]
    );
    assert_eq!(
        completions("", Library, &playlists, &Vec::new, true).len(),
        usable(Library)
    );
    assert_eq!(
        completions("re", Selection, &playlists, &Vec::new, true),
        ["rescan", "restart", "replaygain", "redo", "remove"]
    );
    assert_eq!(
        completions("re", Playlists, &playlists, &Vec::new, true),
        ["rescan", "restart", "replaygain", "redo", "rename"]
    );
    assert_eq!(
        completions("re", Library, &playlists, &Vec::new, true),
        ["rescan", "restart", "replaygain", "redo"]
    );
    assert_eq!(
        completions("mode r", Library, &playlists, &Vec::new, true),
        ["mode repeat", "mode repeat-one"]
    );
    assert_eq!(
        completions("vi ", Library, &playlists, &Vec::new, true),
        [
            "view library",
            "view queue",
            "view selection",
            "view playlists",
            "view sampler",
            "view loops",
            "view tape",
            "view dj",
            "view mix",
            "view next",
            "view prev"
        ]
    );
    // Playlist names match without regard to case.
    assert_eq!(
        completions("playlist la", Library, &playlists, &Vec::new, true),
        ["playlist Late Night"]
    );
    assert_eq!(
        completions("rename ", Playlists, &playlists, &Vec::new, true),
        ["rename Late Night", "rename dawn"]
    );
    assert!(completions("rename ", Library, &playlists, &Vec::new, true).is_empty());
    assert_eq!(
        completions("theme ", Playlists, &playlists, &Vec::new, true),
        ["theme system", "theme light", "theme dark"]
    );
    assert!(completions("seek ", Library, &playlists, &Vec::new, true).is_empty());
    assert!(completions("zz ", Library, &playlists, &Vec::new, true).is_empty());
}

#[test]
fn tab_cycles_forward_and_back_and_typing_starts_afresh() {
    let mut line = CommandLine::default();
    line.push('p');
    line.complete(true, Library, &[], &Vec::new, true);
    assert_eq!(line.text, "play");
    line.complete(true, Library, &[], &Vec::new, true);
    assert_eq!(line.text, "playlist");
    for _ in 0..6 {
        line.complete(true, Library, &[], &Vec::new, true);
    }
    assert_eq!(line.text, "play", "the cycle does not wrap");
    line.complete(false, Library, &[], &Vec::new, true);
    assert_eq!(line.text, "pick");

    // Typing ends the cycle, so Tab now completes the new text.
    line.text.clear();
    "playlist ".chars().for_each(|c| line.push(c));
    line.complete(true, Library, &["late".into()], &Vec::new, true);
    assert_eq!(line.text, "playlist late");

    let mut back = CommandLine::default();
    back.push('p');
    back.complete(false, Library, &[], &Vec::new, true);
    assert_eq!(back.text, "pick", "shift-tab does not start from the last");

    let mut none = CommandLine::default();
    none.push('z');
    none.complete(true, Library, &[], &Vec::new, true);
    assert_eq!(none.text, "z");
}

fn history(lines: &[&str]) -> History {
    let mut h = History::default();
    for l in lines {
        h.push(l);
    }
    h
}

#[test]
fn history_skips_blanks_and_repeats_and_keeps_the_newest() {
    let h = history(&["seek 10", "seek 10", "  ", "mode shuffle", "seek 10"]);
    assert_eq!(h.lines(), ["seek 10", "mode shuffle", "seek 10"]);

    let mut full = History::default();
    for i in 0..HISTORY_LEN + 5 {
        full.push(&format!("seek {i}"));
    }
    assert_eq!(full.lines().len(), HISTORY_LEN);
    assert_eq!(full.lines()[0], "seek 5");

    // One entry, as the saved history reads it back.
    let pasted = history(&["search a\nb\r\n"]);
    assert_eq!(pasted.lines(), ["search a b"]);
}

#[test]
fn up_recalls_lines_starting_with_what_was_typed_and_down_returns_to_it() {
    let h = history(&["seek 10", "mode shuffle", "seek 1:00", "volume 50"]);
    let mut line = CommandLine::default();
    line.push('s');
    line.push('e');

    line.recall(true, &h);
    assert_eq!(line.text, "seek 1:00");
    line.recall(true, &h);
    assert_eq!(line.text, "seek 10");
    line.recall(true, &h);
    assert_eq!(line.text, "seek 10", "up past the oldest match moved");
    line.recall(false, &h);
    assert_eq!(line.text, "seek 1:00");
    line.recall(false, &h);
    assert_eq!(
        line.text, "se",
        "down past the newest did not restore the draft"
    );

    // Unfiltered from an empty line; editing a recalled line starts a new draft.
    let mut empty = CommandLine::default();
    empty.recall(true, &h);
    assert_eq!(empty.text, "volume 50");
    empty.pop();
    empty.recall(true, &h);
    assert_eq!(empty.text, "volume 50", "the edited line is the new draft");
    empty.push('!');
    empty.recall(true, &h);
    assert_eq!(empty.text, "volume 50!", "no match should leave the text");
    empty.recall(false, &h);
    assert_eq!(empty.text, "volume 50!");

    let mut nothing = CommandLine::default();
    nothing.push('x');
    nothing.recall(true, &h);
    nothing.recall(false, &h);
    assert_eq!(nothing.text, "x");
}

/// The default action for `key` in `view`.
fn default_key(key: &str, view: View) -> Option<Action> {
    Keymap::default()
        .lookup(Key::parse(key).unwrap(), view)
        .cloned()
}

#[test]
fn default_keys_map_to_actions_by_view() {
    assert_eq!(default_key(":", Library), Some(Action::StartCommand));
    assert_eq!(default_key("d", Selection), Some(Action::Remove));
    assert_eq!(default_key("d", Playlists), Some(Action::DeletePlaylist));
    assert_eq!(default_key("d", Library), None);
    // The DJ view keeps search; its deck B cue is `m`.
    assert_eq!(default_key("/", View::Dj), Some(Action::StartSearch));
    assert!(matches!(default_key("m", View::Dj), Some(Action::Dj(_))));
    assert_eq!(default_key("r", Library), None);
    assert_eq!(default_key("a", Selection), None);
    assert_eq!(default_key("J", Selection), Some(Action::MoveTrack(1)));
    assert_eq!(default_key("|", Sampler), Some(Action::Fit(Some(true))));
    assert_eq!(default_key("|", Library), None);
    assert_eq!(default_key("shift-down", Library), Some(Action::Cursor(1)));
    assert_eq!(
        default_key("shift-down", Selection),
        Some(Action::MoveTrack(1))
    );
    assert_eq!(
        default_key("shift-left", Library),
        Some(Action::SeekBy(-30))
    );
    assert_eq!(default_key("pagedown", Library), Some(Action::Cursor(10)));
    assert_eq!(default_key("\\", Library), Some(Action::SetSpeed(0)));
    // Chords are bound only where named, so Ctrl-M is not `M`.
    assert_eq!(default_key("ctrl-m", Library), None);
    // The sampler's arrows, range keys and edit keys; the mark keys are global.
    use playr_app::action::Nudge;
    assert_eq!(
        default_key("right", View::Sampler),
        Some(Action::Nudge(Nudge::Columns(1)))
    );
    assert_eq!(default_key("right", Library), Some(Action::SeekBy(5)));
    assert_eq!(default_key("i", View::Sampler), Some(Action::RangeIn(None)));
    assert_eq!(
        default_key("o", View::Sampler),
        Some(Action::RangeOut(None))
    );
    assert_eq!(default_key("{", View::Sampler), Some(Action::PrevMark));
    assert_eq!(default_key("}", Library), Some(Action::NextMark));
    assert_eq!(default_key(",", Library), Some(Action::PrevMark));
    assert_eq!(
        default_key(",", View::Sampler),
        Some(Action::AuditionSlice(false))
    );
    assert_eq!(
        default_key("<", View::Sampler),
        Some(Action::MoveSelected(Nudge::Columns(-1)))
    );
    assert_eq!(
        default_key(">", View::Sampler),
        Some(Action::MoveSelected(Nudge::Columns(1)))
    );
    assert_eq!(default_key("#", View::Sampler), Some(Action::SnapSelected));
    assert_eq!(
        default_key("backspace", View::Sampler),
        Some(Action::RemoveSelected)
    );
    assert_eq!(default_key("D", View::Sampler), Some(Action::Deselect));
    assert_eq!(default_key("u", View::Sampler), Some(Action::Undo));
    assert_eq!(default_key("r", View::Sampler), Some(Action::Redo));
    assert_eq!(default_key("r", Playlists), Some(Action::StartRename));
    // n and p skip tracks in the sampler as everywhere else.
    assert_eq!(default_key("n", View::Sampler), Some(Action::Next));
    assert_eq!(default_key("<", Library), None);
    assert_eq!(default_key("l", View::Sampler), Some(Action::Loop(None)));
    assert_eq!(
        default_key("esc", View::Sampler),
        Some(Action::DiscardSlices)
    );
    // Brackets select a range end in the sampler; parentheses change speed.
    use playr_app::sampler::Edge;
    assert_eq!(
        default_key("[", View::Sampler),
        Some(Action::PickEdge(Edge::Start))
    );
    assert_eq!(default_key("[", Library), None);
    assert_eq!(default_key("(", Library), Some(Action::SpeedBy(-100)));
    assert_eq!(default_key(")", View::Sampler), Some(Action::SpeedBy(100)));
}

/// Every default binding is a command line that parses back to its action,
/// in every view the binding applies to.
#[test]
fn every_default_key_runs_a_command_usable_in_its_views() {
    for b in Keymap::default().bindings() {
        let action = b.action.clone().expect("no default binds a key to nothing");
        let views = match b.view {
            Some(v) => vec![v],
            None => View::ALL.to_vec(),
        };
        let text = line(&action, b.view);
        if action == Action::StartCommand {
            assert_eq!(text, "command");
            continue;
        }
        for view in views {
            assert_eq!(
                parse(&text, view),
                Ok(action.clone()),
                "{} in {view:?}: {action:?} as {text:?}",
                b.key
            );
        }
    }
}

#[test]
fn map_and_unmap_parse_a_view_a_key_and_a_command() {
    let key = |k| Key::parse(k).unwrap();
    assert_eq!(
        lib("map L seek +60"),
        Ok(Action::Map {
            view: None,
            key: key("L"),
            action: Some(Box::new(Action::SeekBy(60)))
        })
    );
    assert_eq!(
        lib("map selection x remove"),
        Ok(Action::Map {
            view: Some(Selection),
            key: key("x"),
            action: Some(Box::new(Action::Remove))
        })
    );
    assert_eq!(
        lib("map playlists d nop"),
        Ok(Action::Map {
            view: Some(Playlists),
            key: key("d"),
            action: None
        })
    );
    assert_eq!(
        lib("map ; command"),
        Ok(Action::Map {
            view: None,
            key: key(";"),
            action: Some(Box::new(Action::StartCommand))
        })
    );
    assert_eq!(
        lib("unmap selection d"),
        Ok(Action::Unmap {
            view: Some(Selection),
            key: key("d")
        })
    );
    assert_eq!(
        lib("map d delete"),
        Err(":delete works in the playlists view; use map playlists d delete".into())
    );
    // Several views take it, so no one view is suggested.
    assert_eq!(
        lib("map d remove"),
        Err(":remove works in the selection, queue, loops and sampler views".into())
    );
    assert_eq!(
        lib("map x map y quit"),
        Err("a key cannot run :map or :unmap".into())
    );
    assert_eq!(lib("map x"), Err("usage: :map [VIEW] KEY COMMAND".into()));
    assert_eq!(lib("map selection"), Err("not a key: selection".into()));
    assert_eq!(lib("unmap d q"), Err("usage: :unmap [VIEW] KEY".into()));
    assert_eq!(lib("map zz quit"), Err("not a key: zz".into()));
}

#[test]
fn command_lines_round_trip_through_parse() {
    for text in [
        "search artist:evans",
        "seek 83.5",
        "seek -30",
        "volume 60",
        "volume +2.5",
        "speed -3",
        "speed =-3",
        "analyze",
        "analyze /music/new arrivals",
        "mode repeat-one",
        "replaygain album",
        "theme light",
        "mark 1.25",
        "save late night",
        "playlist late night",
        "map shift-right seek +60",
        "map selection ctrl-x nop",
        "unmap playlists f5",
        "scan /music/new arrivals",
        "open /music/a.flac",
    ] {
        let action = parse(text, Library).unwrap();
        assert_eq!(line(&action, Some(Library)), text);
    }
}

#[test]
fn export_and_slice_choose_how_the_track_is_cut() {
    use playr_app::action::Slicing;
    for (text, cut) in [
        ("slice region", Slicing::Region),
        ("slice marks", Slicing::Marks),
        ("slice 16", Slicing::Equal(16)),
        ("slice onsets", Slicing::Onsets(None)),
        ("slice onsets 0.8", Slicing::Onsets(Some(0.8))),
        ("slice beats 4", Slicing::Beats(4.0)),
        ("slice beats 8", Slicing::Beats(8.0)),
        ("slice beats 0.5", Slicing::Beats(0.5)),
        ("slice beats 0.125", Slicing::Beats(0.125)),
    ] {
        assert_eq!(lib(text), Ok(Action::Slice(cut)), "{text}");
        for view in [Selection, Playlists] {
            assert_eq!(
                parse(text, view),
                Ok(Action::Slice(cut)),
                "{text} in {view:?}"
            );
        }
    }
    assert_eq!(
        line(&Action::Slice(Slicing::Onsets(Some(0.5))), None),
        "slice onsets 0.5"
    );
    assert_eq!(line(&Action::Slice(Slicing::Equal(8)), None), "slice 8");
    assert_eq!(
        line(&Action::Slice(Slicing::Onsets(None)), None),
        "slice onsets"
    );
    assert_eq!(
        line(&Action::Slice(Slicing::Beats(8.0)), None),
        "slice beats 8"
    );
    assert_eq!(
        line(&Action::Slice(Slicing::Beats(0.5)), None),
        "slice beats 0.5"
    );
    // With no count, a bar of 4/4.
    assert_eq!(lib("slice beats"), Ok(Action::Slice(Slicing::Beats(4.0))));
    // Down to a 32nd note in 4/4, and not past 16 bars.
    for text in [
        "slice beats 0",
        "slice beats 0.1",
        "slice beats -1",
        "slice beats 65",
        "slice beats x",
    ] {
        assert_eq!(
            lib(text),
            Err("beats a slice are 0.125 to 64".into()),
            "{text}"
        );
    }
    assert_eq!(lib("slice 1"), Err("slices are 2 to 256".into()));
    assert_eq!(lib("slice 257"), Err("slices are 2 to 256".into()));
    assert_eq!(
        lib("slice onsets 2"),
        Err("onset sensitivity is 0 to 1".into())
    );
    assert_eq!(
        lib("slice"),
        Err("usage: :slice region|marks|N|onsets [S]|beats [N]".into())
    );
    assert_eq!(
        lib("slice bars"),
        Err("usage: :slice region|marks|N|onsets [S]|beats [N]".into())
    );
    assert_eq!(
        lib("slice region 2"),
        Err("usage: :slice region|marks|N|onsets [S]|beats [N]".into())
    );
    assert_eq!(lib("export"), Err("unknown command: export".into()));
}

#[test]
fn the_cheatsheet_lists_every_command_under_its_view() {
    // A Windows checkout may end lines with CRLF.
    let sheet = include_str!("../../../docs/cheatsheet.md").replace("\r\n", "\n");
    let section = |heading: &str| {
        let start = sheet
            .find(&format!("## {heading}\n"))
            .unwrap_or_else(|| panic!("no {heading} section"));
        let rest = &sheet[start + 1..];
        &rest[..rest.find("\n## ").unwrap_or(rest.len())]
    };
    for c in COMMANDS {
        let heading = match c.view {
            None if c.extension => "Extensions",
            None => "Every view",
            Some(view) => view.title(),
        };
        let usage = format!("`:{} {}", c.name, c.args.replace('|', "\\|"));
        let usage = format!("{}`", usage.trim_end());
        assert!(
            section(heading).contains(&usage),
            "{usage} missing from the {heading} section of docs/cheatsheet.md"
        );
    }
}

#[test]
fn scan_and_open_take_a_path_with_home_as_tilde() {
    let home = std::env::home_dir().unwrap();
    assert_eq!(
        lib("scan ~/music/new arrivals"),
        Ok(Action::Scan(home.join("music/new arrivals")))
    );
    assert_eq!(
        lib("open \"/music/a b.flac\""),
        Ok(Action::Open(vec!["/music/a b.flac".into()]))
    );
    assert_eq!(lib("open ~"), Ok(Action::Open(vec![home.clone()])));
    // Only `~` and `~/` name the home directory; `~bob` is a relative path.
    assert_eq!(lib("scan ~bob"), Ok(Action::Scan("~bob".into())));
    assert_eq!(lib("scan"), Err("usage: :scan DIR".into()));
    assert_eq!(lib("open"), Err("usage: :open PATH".into()));
    assert_eq!(lib("rescan"), Ok(Action::Rescan));
    assert_eq!(lib("sync"), Ok(Action::Rescan));
    assert_eq!(
        lib("rescan ~/music"),
        Err(":rescan takes no arguments".into())
    );
    assert_eq!(lib("prune"), Ok(Action::Prune(None)));
    assert_eq!(lib("roots"), Ok(Action::ShowRoots));
    assert_eq!(lib("device"), Ok(Action::ShowDevice));
    assert_eq!(lib("dev"), Ok(Action::ShowDevice));
    assert_eq!(lib("device x"), Err(":device takes no arguments".into()));
    // `:roots add DIR` is another spelling of `:scan DIR`.
    assert_eq!(
        lib("roots add ~/music"),
        Ok(Action::Scan(home.join("music")))
    );
    assert_eq!(
        lib("roots rm ~/music"),
        Ok(Action::ForgetRoot(home.join("music")))
    );
    assert_eq!(lib("roots add"), Err("usage: :roots [add|rm DIR]".into()));
    assert_eq!(lib("roots rm"), Err("usage: :roots [add|rm DIR]".into()));
    assert_eq!(
        lib("roots wat ~/music"),
        Err("usage: :roots [add|rm DIR]".into())
    );
    assert_eq!(
        lib("prune ~/music"),
        Ok(Action::Prune(Some(home.join("music"))))
    );
}

#[test]
fn the_selection_commands_parse_in_the_sampler_only() {
    use playr_app::action::Nudge;
    use std::time::Duration;
    let sampler = |line: &str| parse(line, Sampler);
    let library = |line: &str| parse(line, Library);

    assert_eq!(
        sampler("select 1:30"),
        Ok(Action::SelectMarkAt(Duration::from_secs(90)))
    );
    assert_eq!(sampler("select"), Err("usage: :select TIME".into()));
    assert_eq!(sampler("deselect"), Ok(Action::Deselect));
    assert_eq!(
        sampler("move -1"),
        Ok(Action::MoveSelected(Nudge::Columns(-1)))
    );
    assert_eq!(
        sampler("move +10%"),
        Ok(Action::MoveSelected(Nudge::Percent(10)))
    );
    assert_eq!(
        sampler("move-to 0:02"),
        Ok(Action::MoveSelectedTo(Duration::from_secs(2)))
    );
    assert_eq!(sampler("move-to"), Err("usage: :move-to TIME".into()));
    assert_eq!(
        sampler("select-slice 1"),
        Ok(Action::SelectSliceAt(Duration::from_secs(1)))
    );
    assert_eq!(
        sampler("scrub 0:02"),
        Ok(Action::Scrub(Duration::from_secs(2)))
    );
    assert_eq!(sampler("scrub"), Err("usage: :scrub TIME".into()));
    assert_eq!(sampler("onset"), Ok(Action::SnapSelected));
    assert_eq!(sampler("remove"), Ok(Action::RemoveSelected));
    assert_eq!(sampler("edge +1"), Err("usage: :edge start|end".into()));
    // Undo works in every view.
    assert_eq!(library("undo"), Ok(Action::Undo));
    assert_eq!(library("redo"), Ok(Action::Redo));
    // The cursor is gone.
    assert!(sampler("cursor off").is_err());
    assert!(sampler("mark-pick next").is_err());

    // They belong to the sampler, so elsewhere they say where to go.
    assert_eq!(
        library("deselect"),
        Err(":deselect works in the sampler view".into())
    );
    assert_eq!(
        library("onset"),
        Err(":onset works in the sampler view".into())
    );
    // `move` and `remove` are the selection's there, and the sampler's here.
    assert_eq!(parse("remove", Selection), Ok(Action::Remove));
    assert_eq!(parse("move +1", Selection), Ok(Action::MoveTrack(1)));
}

#[test]
fn renamed_commands_keep_their_old_names_as_aliases() {
    for (old, new) in [
        ("sync", "rescan"),
        ("next-view", "view next"),
        ("prev-view", "view prev"),
        ("unmark", "mark-undo"),
        ("delmarks", "mark-clear"),
        ("next-mark", "mark-next"),
        ("prev-mark", "mark-prev"),
        ("clear-search", "search-clear"),
    ] {
        assert_eq!(lib(old), lib(new), "{old}");
        assert!(lib(new).is_ok(), "{new}");
    }
    for old in ["move-mark 0:02", "mark-move 0:02"] {
        assert_eq!(parse(old, Sampler), parse("move-to 0:02", Sampler), "{old}");
    }
    assert!(parse("move-to 0:02", Sampler).is_ok());
    // An old name still says where it works, by its new name.
    assert_eq!(
        parse("mark-move 0:02", Library),
        Err(":move-to works in the sampler view".into())
    );
    // Help and completion list only the new names.
    let names: Vec<&str> = COMMANDS.iter().map(|c| c.name).collect();
    for old in [
        "sync",
        "unmark",
        "delmarks",
        "move-mark",
        "mark-move",
        "clear-search",
        "next-view",
    ] {
        assert!(!names.contains(&old), "{old} is listed");
    }
    // The shipped bindings use the new names.
    let keys = include_str!("../src/keys.toml");
    for old in [
        "\"unmark\"",
        "\"delmarks\"",
        "\"pick ",
        "\"del-mark\"",
        "\"next-view\"",
    ] {
        assert!(!keys.contains(old), "keys.toml binds {old}");
    }
}

#[test]
fn a_panel_request_becomes_the_action_playr_has_for_it() {
    use playr_app::media::action;
    use souvlaki::{MediaControlEvent as E, MediaPosition, SeekDirection};
    use std::time::Duration;

    // playr has one pause key, so play and pause are the same toggle; each is
    // dropped when it asks for the state playr is already in.
    assert_eq!(action(E::Play, false), Some(Action::TogglePause));
    assert_eq!(action(E::Play, true), None);
    assert_eq!(action(E::Pause, true), Some(Action::TogglePause));
    assert_eq!(action(E::Pause, false), None);
    assert_eq!(action(E::Toggle, true), Some(Action::TogglePause));
    assert_eq!(action(E::Toggle, false), Some(Action::TogglePause));

    assert_eq!(action(E::Next, true), Some(Action::Next));
    assert_eq!(action(E::Previous, true), Some(Action::Prev));
    assert_eq!(action(E::Stop, true), Some(Action::Stop));
    assert_eq!(
        action(E::Seek(SeekDirection::Forward), true),
        Some(Action::SeekBy(10))
    );
    assert_eq!(
        action(
            E::SeekBy(SeekDirection::Backward, Duration::from_secs(30)),
            true
        ),
        Some(Action::SeekBy(-30))
    );
    assert_eq!(
        action(E::SetPosition(MediaPosition(Duration::from_secs(90))), true),
        Some(Action::SeekTo(Duration::from_secs(90)))
    );
    assert_eq!(
        action(E::SetVolume(0.5), true),
        Some(Action::SetVolume(0.5))
    );

    // Opening a URI and raising a window are not playr's to do.
    assert_eq!(action(E::OpenUri("http://example.com".into()), true), None);
    assert_eq!(action(E::Raise, true), None);
    // A boolean shuffle does not map onto playr's four-way mode.
    assert_eq!(action(E::SetShuffle(true), true), None);
}

#[test]
fn columns_and_sort_name_columns() {
    use playr_core::columns::{Column, SortKey};
    assert_eq!(
        lib("columns title tempo"),
        Ok(Action::SetColumns(vec![Column::Title, Column::Tempo]))
    );
    assert_eq!(
        lib("columns title, loudness"),
        Ok(Action::SetColumns(vec![Column::Title, Column::Loudness]))
    );
    assert_eq!(
        lib("sort tempo desc, title"),
        Ok(Action::SetSort(vec![
            SortKey {
                column: Column::Tempo,
                descending: true
            },
            SortKey {
                column: Column::Title,
                descending: false
            },
        ]))
    );
    // Spaces separate keys as commas do; `desc` turns the key before it.
    for text in ["sort tempo desc title", "sort tempo desc,title"] {
        assert_eq!(lib(text), lib("sort tempo desc, title"), "{text}");
    }
    assert_eq!(
        lib("sort tempo title"),
        Ok(Action::SetSort(vec![
            SortKey {
                column: Column::Tempo,
                descending: false
            },
            SortKey {
                column: Column::Title,
                descending: false
            },
        ]))
    );
    assert!(lib("sort desc").unwrap_err().contains("unknown column"));
    assert_eq!(lib("sort off"), Ok(Action::SetSort(Vec::new())));
    assert!(lib("columns").is_err());
    assert!(lib("sort").is_err());
    assert!(lib("columns nope").unwrap_err().contains("unknown column"));
}

#[test]
fn views_step_forward_and_back_in_tab_order() {
    assert_eq!(parse("prev-view", Library), Ok(Action::PrevView));
    assert_eq!(default_key("backtab", Library), Some(Action::PrevView));
    for view in View::ALL {
        assert_eq!(view.step(&View::ALL, 1).step(&View::ALL, -1), view);
    }
    assert_eq!(Library.step(&View::ALL, -1), View::Mix);
    assert_eq!(Library.step(&View::TERMINAL, -1), View::Loops);
    assert_eq!(Sampler.step(&View::TERMINAL, 1), View::Loops);
    assert_eq!(View::Loops.step(&View::TERMINAL, 1), Library);
    assert_eq!(View::Queue.step(&View::ALL, -1), Library);
    // From a view not shown, the first that is.
    assert_eq!(View::Dj.step(&View::TERMINAL, 1), Library);
}

#[test]
fn stop_takes_after_or_a_sleep_time_and_round_trips() {
    assert_eq!(lib("stop"), Ok(Action::Stop));
    assert_eq!(lib("stop after"), Ok(Action::StopAfter));
    assert_eq!(lib("stop in 30:00"), Ok(Action::StopIn(Some(secs(1800.0)))));
    assert_eq!(lib("stop in off"), Ok(Action::StopIn(None)));
    for bad in ["stop in", "stop after 1", "stop soon", "stop in x"] {
        assert!(lib(bad).is_err(), "{bad:?} parsed");
    }
    for action in [
        Action::StopAfter,
        Action::StopIn(Some(secs(1800.0))),
        Action::StopIn(None),
    ] {
        assert_eq!(lib(&line(&action, None)), Ok(action));
    }
}

#[test]
fn bpm_corrects_the_tempo_by_octaves() {
    use playr_core::analysis::TempoFix;
    for (text, fix) in [
        ("bpm x2", TempoFix::Double),
        ("bpm /2", TempoFix::Halve),
        ("bpm reset", TempoFix::Reset),
    ] {
        let action = Action::FixTempo(fix);
        for view in [Library, Sampler] {
            assert_eq!(parse(text, view), Ok(action.clone()), "{text}");
        }
        assert_eq!(line(&action, None), text);
    }
    for text in ["bpm", "bpm x3", "bpm 120"] {
        assert_eq!(
            parse(text, Library),
            Err("usage: :bpm x2|/2|reset".into()),
            "{text}"
        );
    }
}

#[test]
fn tape_commands_parse_in_any_view_and_round_trip() {
    use playr_app::tape::{Dest, LfoSetting as L, Route, Shape};
    use playr_app::tape::{Division, FxSetting as F, Pos, TapeAction as T, VoiceSetting as V};
    use playr_looper::{DelayModel, ReverbModel};
    let pct = Pos::Percent;
    for (text, action) in [
        ("tape load", T::Load(None)),
        ("tape load 3", T::Load(Some(3))),
        ("tape take", T::Take),
        ("tape play", T::Play),
        ("tape stop", T::Stop),
        ("tape reset", T::Reset),
        ("tape 2 clear", T::Clear(2)),
        ("tape 1 eject", T::Eject(1)),
        ("tape 3 fold", T::Fold(Some(3))),
        ("tape fx", T::Fold(None)),
        ("tape 4 more", T::Drawer(4)),
        ("tape save", T::Save),
        ("tape rec", T::Record),
        (
            "tape bounce",
            T::Bounce(Some(playr_app::tape::Bounce::Pass)),
        ),
        (
            "tape bounce long",
            T::Bounce(Some(playr_app::tape::Bounce::Long)),
        ),
        ("tape bounce off", T::Bounce(None)),
        ("tape write off", T::Write(false)),
        ("tape feedback 0.85", T::Feedback(0.85)),
        ("tape wear 0.3", T::Wear(0.3)),
        (
            "tape window 0 50%",
            T::WriteWindow(Pos::Time(Duration::ZERO), pct(50.0)),
        ),
        ("tape 2 on", T::Voice(2, V::On(true))),
        ("tape 2 rate -0.5", T::Voice(2, V::Rate(-0.5))),
        (
            "tape 3 window 25% 75%",
            T::Voice(3, V::Window(pct(25.0), pct(75.0))),
        ),
        (
            "tape 1 window 0.5 1.25",
            T::Voice(
                1,
                V::Window(
                    Pos::Time(Duration::from_millis(500)),
                    Pos::Time(Duration::from_millis(1250)),
                ),
            ),
        ),
        ("tape 2 send 0.6", T::Voice(2, V::Send(0.6))),
        ("tape 2 wear 0.4", T::Voice(2, V::Wear(0.4))),
        ("tape 1 level 0.5", T::Voice(1, V::Level(0.5))),
        ("tape 1 pan -1", T::Voice(1, V::Pan(-1.0))),
        ("tape 1 fade 40", T::Voice(1, V::Fade(40.0))),
        ("tape thin 0.2", T::Thin(0.2)),
        ("tape 2 ping on", T::Voice(2, V::Ping(true))),
        ("tape 1 slew 500", T::Voice(1, V::Slew(500.0))),
        ("tape 3 drive 0.25", T::Voice(3, V::Drive(0.25))),
        ("tape 1 hp 120", T::Voice(1, V::HighPass(120.0))),
        ("tape 2 lp 4500.5", T::Voice(2, V::LowPass(4500.5))),
        ("tape 3 bell 800", T::Voice(3, V::BellHz(800.0))),
        ("tape 3 bell-gain -6.5", T::Voice(3, V::BellGain(-6.5))),
        ("tape 3 bell-q 2", T::Voice(3, V::BellQ(2.0))),
        ("tape 3 solo on", T::Voice(3, V::Solo(true))),
        ("tape 2 mute on", T::Voice(2, V::Mute(true))),
        ("tape 2 mute off", T::Voice(2, V::Mute(false))),
        ("tape 1 delay 0.5", T::Voice(1, V::Delay(0.5))),
        ("tape 4 reverb 0.25", T::Voice(4, V::Reverb(0.25))),
        (
            "tape delay model tape",
            T::Fx(F::DelayModel(DelayModel::Tape)),
        ),
        (
            "tape delay model ping-pong",
            T::Fx(F::DelayModel(DelayModel::PingPong)),
        ),
        ("tape delay time 250", T::Fx(F::Time(250.0))),
        ("tape delay sync off", T::Fx(F::Sync(None))),
        (
            "tape delay sync 3/16",
            T::Fx(F::Sync(Some(Division::DottedEighth))),
        ),
        ("tape delay feedback 0.6", T::Fx(F::Feedback(0.6))),
        ("tape delay tone 3000", T::Fx(F::Tone(3000.0))),
        ("tape delay wow 0.7", T::Fx(F::Wow(0.7))),
        ("tape delay return 0.8", T::Fx(F::DelayReturn(0.8))),
        (
            "tape reverb model jp",
            T::Fx(F::ReverbModel(ReverbModel::Jp)),
        ),
        ("tape reverb size 0.4", T::Fx(F::Size(0.4))),
        ("tape reverb decay 4.5", T::Fx(F::Decay(4.5))),
        ("tape reverb damp 0.2", T::Fx(F::Damp(0.2))),
        ("tape reverb return 0.5", T::Fx(F::ReverbReturn(0.5))),
        ("tape print-fx 0.3", T::Fx(F::Print(0.3))),
        ("tape lfo a triangle", T::Lfo(0, L::Shape(Shape::Triangle))),
        ("tape lfo b 0.25", T::Lfo(1, L::Hz(0.25))),
        ("tape lfo a sync 1/4", T::Lfo(0, L::Sync(Division::Quarter))),
        (
            "tape mod 1 a pan 2 0.5",
            T::Route(
                1,
                Some(Route {
                    lfo: 0,
                    dest: Dest::Pan(1),
                    depth: 0.5,
                }),
            ),
        ),
        (
            "tape mod 4 b delay-time -0.3",
            T::Route(
                4,
                Some(Route {
                    lfo: 1,
                    dest: Dest::DelayTime,
                    depth: -0.3,
                }),
            ),
        ),
        ("tape mod 2 off", T::Route(2, None)),
    ] {
        let action = Action::Tape(action);
        for view in [Library, Sampler] {
            assert_eq!(parse(text, view), Ok(action.clone()), "{text}");
        }
        assert_eq!(line(&action, None), text);
    }
    // Off is either end of the range, which reads back as its frequency.
    for (text, action) in [
        ("tape 1 hp off", T::Voice(1, V::HighPass(20.0))),
        ("tape 1 lp off", T::Voice(1, V::LowPass(20_000.0))),
    ] {
        assert_eq!(parse(text, Library), Ok(Action::Tape(action)), "{text}");
    }
    for (text, error) in [
        ("tape", "usage: :tape"),
        ("tape 5 on", "voices are 1 to 4"),
        ("tape 0 on", "voices are 1 to 4"),
        ("tape 1 rate 5", "rate is -4 to 4"),
        ("tape 1 rate nan", "rate is -4 to 4"),
        ("tape feedback 1.1", "feedback is 0 to 1"),
        ("tape 1 pan 2", "pan is -1 to 1"),
        ("tape 1 fade 2000", "fade is 0 to 1000"),
        ("tape 1 slew 20000", "slew is 0 to 10000"),
        ("tape 1 hp 10", "hp is 20 to 20000"),
        ("tape 1 bell-gain 30", "bell-gain is -18 to 18"),
        ("tape 1 bell-q 0", "bell-q is 0.1 to 10"),
        ("tape 1 filter 0.4", "the filter is now hp HZ and lp HZ"),
        ("tape thin 2", "thin is 0 to 1"),
        ("tape 1 ping maybe", "usage: :tape"),
        ("tape 3 wear -1", "wear is 0 to 1"),
        ("tape window 0 250%", "not a percentage: 250%"),
        ("tape load 9", "not a loop slot: 9"),
        ("tape 1 rate", "usage: :tape"),
        ("tape write maybe", "usage: :tape"),
        ("tape 1 delay 2", "delay is 0 to 1"),
        ("tape delay time 0", "time is 1 to 2000"),
        ("tape delay feedback 1", "feedback is 0 to 0.95"),
        ("tape delay tone 100", "tone is 500 to 20000"),
        ("tape delay sync 1/3", "sync is off, 1/1"),
        (
            "tape delay model spring",
            "delay models: clean, ping-pong, tape",
        ),
        (
            "tape reverb model hall",
            "reverb models: freeverb, zita, jp, plate",
        ),
        ("tape reverb decay 30", "decay is 0.1 to 20"),
        ("tape print-fx 2", "print-fx is 0 to 1"),
        ("tape lfo c sine", "LFOs are a and b"),
        ("tape lfo a 50", "an LFO's rate in Hz is 0.01 to 20"),
        ("tape mod 5 a pan 1 0.5", "slots are 1 to 4"),
        ("tape mod 1 a pan 5 0.5", "no destination pan"),
        ("tape mod 1 a wobble 0.5", "no destination wobble"),
        ("tape mod 1 a pan 1 2", "depth is -1 to 1"),
    ] {
        let got = parse(text, Library).unwrap_err();
        assert!(got.contains(error), "{text}: {got}");
    }
}

#[test]
fn dj_commands_parse_in_any_view_and_round_trip() {
    use playr_app::dj::{Band, CueOut, Curve, DjAction as D, GridEdit as G, Nudge, Range, Side::*};
    use playr_app::fx::{Division, FxSetting as F};
    use playr_app::tape::Pos;
    use playr_looper::{DelayModel, ReverbModel};
    for (text, action) in [
        ("dj a load", D::Load(A)),
        ("dj b take", D::Take(B)),
        ("dj b play", D::Play(B)),
        ("dj a pause", D::Pause(A)),
        ("dj a cue", D::Cue(A)),
        ("dj a cue down", D::CueHold(A, true)),
        ("dj a cue up", D::CueHold(A, false)),
        ("dj b sync", D::Sync(B, true)),
        ("dj b sync off", D::Sync(B, false)),
        ("dj b rate 2.5", D::Rate(B, 2.5)),
        ("dj a range 16", D::Range(A, Range::Medium)),
        ("dj a range 50", D::Range(A, Range::Wide)),
        ("dj b nudge +", D::Nudge(B, Nudge::Ahead)),
        ("dj b nudge -", D::Nudge(B, Nudge::Behind)),
        ("dj b nudge off", D::Nudge(B, Nudge::Off)),
        ("dj a gain -3", D::Gain(A, -3.0)),
        ("dj a level 0.8", D::Level(A, 0.8)),
        ("dj xfade 0.25", D::Xfade(0.25)),
        ("dj quantize on", D::Quantize(true)),
        ("dj cue b", D::CueBus(Some(B))),
        ("dj cue off", D::CueBus(None)),
        ("dj a grid x2", D::Grid(A, G::Double)),
        ("dj a grid /2", D::Grid(A, G::Halve)),
        ("dj a grid <", D::Grid(A, G::Earlier)),
        ("dj a grid >", D::Grid(A, G::Later)),
        ("dj a grid reset", D::Grid(A, G::Reset)),
        ("dj b grid offset -12.5", D::Grid(B, G::Offset(-12.5))),
        ("dj b tap", D::Grid(B, G::Tap)),
        ("dj a eq low -24", D::Eq(A, Band::Low, -24.0)),
        ("dj b eq high 6", D::Eq(B, Band::High, 6.0)),
        ("dj a kill mid on", D::Kill(A, Band::Mid, true)),
        ("dj a filter -0.4", D::Filter(A, -0.4)),
        ("dj b hot 3", D::HotCue(B, 3)),
        ("dj b hot 4 clear", D::HotClear(B, 4)),
        ("dj a jump -4", D::Jump(A, -4.0)),
        ("dj a loop 0.5", D::Loop(A, Some(0.5))),
        ("dj a loop off", D::Loop(A, None)),
        ("dj cue-out 3-4", D::CueOut(CueOut::Channels)),
        ("dj cue-out split", D::CueOut(CueOut::Split)),
        ("dj curve sharp", D::Curve(Curve::Sharp)),
        ("dj curve smooth", D::Curve(Curve::Smooth)),
        ("dj a seek 25%", D::Seek(A, Pos::Percent(25.0))),
        (
            "dj b seek 90",
            D::Seek(B, Pos::Time(std::time::Duration::from_secs(90))),
        ),
        ("dj a mute on", D::Mute(A, true)),
        ("dj b unqueue", D::Unqueue(B)),
        ("dj a mark next", D::Mark(A, true)),
        ("dj b mark prev", D::Mark(B, false)),
        ("dj strict on", D::Strict(true)),
        ("dj xfade a", D::XfadeTo(Some(A))),
        ("dj xfade b", D::XfadeTo(Some(B))),
        ("dj xfade centre", D::XfadeTo(None)),
        ("dj a delay 0.5", D::DelaySend(A, 0.5)),
        ("dj b reverb 0.25", D::ReverbSend(B, 0.25)),
        (
            "dj delay model ping-pong",
            D::Fx(F::DelayModel(DelayModel::PingPong)),
        ),
        ("dj delay sync 1/4", D::Fx(F::Sync(Some(Division::Quarter)))),
        ("dj delay time 300", D::Fx(F::Time(300.0))),
        ("dj delay feedback 0.5", D::Fx(F::Feedback(0.5))),
        (
            "dj reverb model plate",
            D::Fx(F::ReverbModel(ReverbModel::Plate)),
        ),
        ("dj reverb decay 3", D::Fx(F::Decay(3.0))),
        ("dj reverb return 0.7", D::Fx(F::ReverbReturn(0.7))),
    ] {
        let action = Action::Dj(action);
        for view in [Library, Sampler] {
            assert_eq!(parse(text, view), Ok(action.clone()), "{text}");
        }
        assert_eq!(line(&action, None), text);
    }
    for (text, error) in [
        ("dj", "usage: :dj"),
        ("dj c play", "usage: :dj"),
        ("dj a", "usage: :dj"),
        ("dj a rate 60", "rate is -50 to 50"),
        ("dj a range 10", "usage: :dj"),
        ("dj a gain 13", "gain is -12 to 12"),
        ("dj a level 2", "level is 0 to 1"),
        ("dj xfade -1", "xfade is 0 to 1"),
        ("dj a grid offset 5000", "offset is -1000 to 1000"),
        ("dj a sync maybe", "usage: :dj"),
        ("dj a eq low 7", "eq is -24 to 6"),
        ("dj a eq bass 0", "usage: :dj"),
        ("dj a filter 2", "filter is -1 to 1"),
        ("dj a hot 5", "hot cues are 1 to 4"),
        ("dj a loop 3", "loops are 0.25"),
        ("dj a jump 100", "jump is -64 to 64"),
        ("dj cue-out 5-6", "usage: :dj"),
        ("dj a delay 2", "delay is 0 to 1"),
        ("dj delay feedback 1", "feedback is 0 to 0.95"),
        (
            "dj reverb model hall",
            "reverb models: freeverb, zita, jp, plate",
        ),
        ("dj print-fx 0.5", "usage: :dj"),
    ] {
        let got = parse(text, Library).unwrap_err();
        assert!(got.contains(error), "{text}: {got}");
    }
}

#[test]
fn mix_commands_parse_in_any_view_and_round_trip() {
    use playr_app::mix::{Law, MixAction as M, Strip};
    for (text, action) in [
        ("mix", M::Show),
        ("mix tape 80", M::Set(Strip::Tape, 0.8)),
        ("mix decks -10", M::By(Strip::Decks, -0.1)),
        ("mix headphones +5", M::By(Strip::Headphones, 0.05)),
        ("mix master 0", M::Set(Strip::Master, 0.0)),
        ("mix player mute", M::Mute(Strip::Player, None)),
        ("mix player mute on", M::Mute(Strip::Player, Some(true))),
        ("mix master mute off", M::Mute(Strip::Master, Some(false))),
        ("mix law", M::Law(None)),
        ("mix law cubic", M::Law(Some(Law::Cubic))),
        ("mix law db", M::Law(Some(Law::Db))),
        ("mix rec", M::Record),
    ] {
        let action = Action::Mix(action);
        for view in [Library, Sampler] {
            assert_eq!(parse(text, view), Ok(action.clone()), "{text}");
        }
        assert_eq!(line(&action, None), text);
    }
    assert_eq!(
        lib("mix tape =60"),
        Ok(Action::Mix(M::Set(Strip::Tape, 0.6)))
    );
    for (text, error) in [
        ("mix tape 101", "tape is 0 to 100"),
        ("mix tape =-5", "tape is 0 to 100"),
        ("mix tape loud", "not a percentage: loud"),
        ("mix tape +inf", "not a percentage: inf"),
        ("mix tape nan", "not a percentage: nan"),
        ("mix sampler 50", "usage: :mix"),
        ("mix tape", "usage: :mix"),
        ("mix tape mute maybe", "usage: :mix"),
        ("mix law linear", "usage: :mix"),
    ] {
        let got = lib(text).unwrap_err();
        assert!(got.starts_with(error), "{text}: {got}");
    }
}

#[test]
fn loops_view_commands_parse_there_and_round_trip() {
    use playr_app::action::LoopAction;
    let l = |line: &str| parse(line, View::Loops);
    for (text, action) in [
        ("load", LoopAction::Load(None)),
        ("load 3", LoopAction::Load(Some(3))),
        ("beats 8", LoopAction::Beats(8)),
        ("key F#m", LoopAction::Key(Some("F#m".into()))),
        ("key -", LoopAction::Key(None)),
    ] {
        let action = Action::LoopLib(action);
        assert_eq!(l(text), Ok(action.clone()), "{text:?}");
        assert_eq!(line(&action, Some(View::Loops)), text);
    }
    assert_eq!(l("load 5"), Err("voices are 1 to 4".into()));
    assert_eq!(l("beats 0"), Err("beats are 1 to 1024".into()));
    assert_eq!(l("key"), Err("usage: :key KEY | -".into()));
    assert_eq!(l("remove"), Ok(Action::Remove));
    assert_eq!(l("play"), Ok(Action::Activate));
    assert!(parse("beats 8", Library).is_err());
    assert_eq!(
        default_key("6", Library),
        Some(Action::ShowView(View::Loops))
    );
    // Loops load from the Tape tab's lanes, or with :load; no key loads.
    for key in ["@", "enter"] {
        assert!(
            !matches!(
                default_key(key, View::Loops),
                Some(Action::LoopLib(LoopAction::Load(_)))
            ),
            "{key}"
        );
    }
    // A Mac's delete key sends backspace.
    for key in ["d", "backspace", "delete"] {
        assert_eq!(default_key(key, View::Loops), Some(Action::Remove), "{key}");
    }
}
