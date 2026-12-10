use super::*;
use crate::protocol;

#[test]
fn encoders_match_the_manual_and_nt_helper() {
    assert_eq!(
        wire::set_value(3, 200, -30).unwrap(),
        (0x46, vec![3, 0, 1, 72, 3, 127, 98])
    );
    assert!(wire::set_value(0, 0, 40000).is_err());
    assert_eq!(
        wire::set_string(1, 2, "hi"),
        (0x53, vec![1, 0, 0, 2, b'h', b'i', 0])
    );
    assert_eq!(
        wire::slot_name(4, "Kick"),
        (0x51, vec![4, b'K', b'i', b'c', b'k', 0])
    );
    assert_eq!(
        wire::add("clck", &[1]).unwrap(),
        (0x32, vec![b'c', b'l', b'c', b'k', 0, 0, 1])
    );
    assert!(wire::add("toolong", &[]).is_err());
    assert_eq!(wire::remove(2), (0x33, vec![2]));
    assert_eq!(wire::move_to(2, 0), (0x37, vec![2, 0]));
    assert_eq!(
        wire::respecify(1, &[2, 3]).unwrap(),
        (0x3A, vec![1, 2, 0, 0, 2, 0, 0, 3])
    );
    assert_eq!(wire::preset_name("P"), (0x47, vec![b'P', 0]));
    assert_eq!(
        wire::load_preset("/presets/a.json", false).1[..3],
        [0, b'/', b'p']
    );
    assert_eq!(wire::save_preset(false), (0x36, vec![1]));
    // 2026-12-09 16:17:02, local time as if UTC: 0x6B197EFE.
    assert_eq!(
        wire::set_clock(0x6B19_7EFE),
        (0x04, vec![6, 88, 101, 125, 126])
    );
    assert_eq!(wire::save_preset(true), (0x36, vec![2]));
    assert_eq!(
        wire::bus_name(5, "Kick"),
        (0x5A, vec![1, 1, 5, b'K', b'i', b'c', b'k', 0])
    );
    assert_eq!(wire::bus_name(5, ""), (0x5A, vec![1, 1, 5, 0]));
    assert_eq!(
        wire::display_mode(DisplayMode::OverviewVus),
        (0x20, vec![3])
    );
    let style = VisualStyle {
        left_indent: 2,
        right_indent: 1,
        line_above: true,
        line_below: false,
        bracket: 3,
    };
    assert_eq!(
        wire::visual_style(6, &style),
        (0x54, vec![6, 1, 2, 1, 1, 0, 3])
    );
    assert_eq!(
        wire::perf_item(4, Some((2, 7, 0, 100, "Up", "Lo"))).unwrap(),
        (
            0x58,
            vec![
                1, 4, 1, 2, 0, 0, 7, 0, 0, 0, 0, 0, 100, b'U', b'p', 0, b'L', b'o', 0
            ]
        )
    );
    assert_eq!(wire::perf_item(4, None).unwrap(), (0x58, vec![1, 4, 0]));
}

#[test]
fn remote_actions() {
    assert_eq!(
        wire::remote(Remote::Press(8)).unwrap(),
        vec![(0x78, vec![1, 8])]
    );
    assert!(wire::remote(Remote::Press(9)).is_err());
    assert_eq!(
        wire::remote(Remote::Release(0)).unwrap(),
        vec![(0x78, vec![2, 0])]
    );
    assert_eq!(
        wire::remote(Remote::Turn {
            encoder: 1,
            delta: -1
        })
        .unwrap(),
        vec![(0x78, vec![3, 1, 0x7F])]
    );
    let big = wire::remote(Remote::Turn {
        encoder: 0,
        delta: 100,
    })
    .unwrap();
    assert_eq!(big, vec![(0x78, vec![3, 0, 63]), (0x78, vec![3, 0, 37])]);
    assert_eq!(
        wire::remote(Remote::Pot {
            pot: 2,
            value: 4095
        })
        .unwrap(),
        vec![(0x78, vec![4, 2, 0x7F, 31])]
    );
    assert!(wire::remote(Remote::Pot { pot: 3, value: 0 }).is_err());
    assert!(
        wire::remote(Remote::Turn {
            encoder: 0,
            delta: 0
        })
        .is_err()
    );
}

/// A 0x4B reply payload for slot 0, parameter 2 with these 25 bytes.
fn reply(version: u8, d: &[u8]) -> Vec<u8> {
    let mut p = vec![0, 0, 0, 2, version];
    p.extend(d);
    p
}

#[test]
fn mapping_changes_keep_unknown_bits() {
    let mut d = vec![0u8; 25];
    d[2] = 0x7C; // CV flags we do not know
    d[18] = 0x78; // I2C flags we do not know
    let cv = change_mapping(
        8,
        &d,
        MappingKind::Cv,
        &MappingFields {
            input: Some(3),
            unipolar: Some(true),
            delta: Some(40),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(cv[2], 0x7D);
    let (_, m) = protocol::mapping(&reply(8, &cv)).unwrap();
    let c = m.cv.unwrap();
    assert_eq!((c.input, c.unipolar, c.delta), (3, true, 40));
    assert!(m.is_active());

    let midi = change_mapping(
        8,
        &cv,
        MappingKind::Midi,
        &MappingFields {
            cc: Some(74),
            channel: Some(9),
            enabled: Some(true),
            min: Some(-100),
            max: Some(100),
            view_change: Some(false),
            midi_type: Some(MidiType::NoteToggle),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(&midi[..7], &cv[..7], "the CV section is untouched");
    let (_, m) = protocol::mapping(&reply(8, &midi)).unwrap();
    let mm = m.midi.unwrap();
    assert_eq!(
        (
            mm.cc,
            mm.channel,
            mm.enabled,
            mm.min,
            mm.max,
            mm.view_change,
            mm.kind
        ),
        (74, 9, true, -100, 100, false, 2)
    );

    let i2c = change_mapping(
        8,
        &midi,
        MappingKind::I2c,
        &MappingFields {
            cc: Some(200),
            enabled: Some(true),
            ignore_when_bypassed: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(i2c[18] & 0x78, 0x78, "unknown I2C flags kept");
    let (_, m) = protocol::mapping(&reply(8, &i2c)).unwrap();
    let ii = m.i2c.unwrap();
    assert_eq!(
        (ii.cc, ii.enabled, ii.ignore_when_bypassed),
        (200, true, true)
    );

    let (cmd, payload) = wire::mapping(0, 2, MappingKind::I2c, 8, &i2c);
    assert_eq!(cmd, 0x4F);
    assert_eq!(&payload[..5], &[0, 0, 0, 2, 8]);
    assert_eq!(&payload[5..], &i2c[16..25]);
}

#[test]
fn mapping_changes_refuse_bad_input() {
    let d = vec![0u8; 25];
    let midi = |f: MappingFields| change_mapping(8, &d, MappingKind::Midi, &f);
    assert!(
        midi(MappingFields {
            cc: Some(128),
            ..Default::default()
        })
        .is_err()
    );
    assert!(
        midi(MappingFields {
            channel: Some(16),
            ..Default::default()
        })
        .is_err()
    );
    assert!(change_mapping(5, &d, MappingKind::Cv, &MappingFields::default()).is_err());
    assert!(change_mapping(8, &d[..20], MappingKind::Cv, &MappingFields::default()).is_err());
    // v8-only fields are refused on v6/v7 instead of silently ignored.
    assert!(
        change_mapping(
            7,
            &d,
            MappingKind::Midi,
            &MappingFields {
                view_change: Some(false),
                ..Default::default()
            }
        )
        .is_err()
    );
    assert!(
        change_mapping(
            7,
            &d,
            MappingKind::I2c,
            &MappingFields {
                ignore_when_bypassed: Some(true),
                ..Default::default()
            }
        )
        .is_err()
    );
    // GUIDs must be printable ASCII (no NUL or control chars), tuning non-empty.
    assert!(wire::add("\0\0\0\0", &[]).is_err());
    assert!(wire::add("\x01abc", &[]).is_err());
    assert!(wire::tuning(0x11, "").is_err());
    assert!(wire::tuning(0x11, "   \n\t").is_err());
}

#[test]
fn fields_for_another_kind_are_named() {
    let f = MappingFields {
        cc: Some(3),
        input: Some(1),
        ..Default::default()
    };
    assert_eq!(misplaced(MappingKind::Cv, &f), vec!["cc"]);
    assert_eq!(misplaced(MappingKind::Midi, &f), vec!["input"]);
}

#[test]
fn names_must_be_printable_ascii() {
    assert!(ascii("bus name", "Kick", 11).is_ok());
    assert!(ascii("bus name", "Kick drum bus", 11).is_err());
    assert!(ascii("bus name", "Kïck", 11).is_err());
}

#[test]
fn encoder_turns_are_bounded() {
    for delta in [i32::MIN, -6401, 6401, i32::MAX] {
        assert!(
            wire::remote(Remote::Turn { encoder: 0, delta }).is_err(),
            "{delta}"
        );
    }
    let most = wire::remote(Remote::Turn {
        encoder: 0,
        delta: -6400,
    })
    .unwrap();
    assert_eq!(most.len(), 100);
}

#[test]
fn cv_fields_are_checked_not_wrapped() {
    let d = vec![0u8; 25];
    let cv = |f: MappingFields| change_mapping(8, &d, MappingKind::Cv, &f);
    for f in [
        MappingFields {
            input: Some(128),
            ..Default::default()
        },
        MappingFields {
            source: Some(200),
            ..Default::default()
        },
        MappingFields {
            volts: Some(128),
            ..Default::default()
        },
    ] {
        assert_eq!(cv(f.clone()).unwrap_err().code, "invalid_argument", "{f:?}");
    }
    // Signed 16-bit delta round-trips (including negative values and extremes).
    for delta in [-40i16, i16::MIN, -1, 0, i16::MAX] {
        let raw = cv(MappingFields {
            delta: Some(delta),
            ..Default::default()
        })
        .unwrap();
        if delta == -40 {
            // Wire layout matches dnt_preset_editor.html: (delta>>14)&3, (delta>>7)&0x7f, delta&0x7f.
            assert_eq!(&raw[4..7], &[0x03, 0x7F, 0x58]);
        }
        let (_, m) = protocol::mapping(&reply(8, &raw)).unwrap();
        assert_eq!(m.cv.unwrap().delta, delta, "delta {delta}");
    }
}

#[test]
fn style_patches_merge_and_check_ranges() {
    let current = VisualStyle {
        left_indent: 2,
        right_indent: 1,
        line_above: true,
        line_below: false,
        bracket: 3,
    };
    let s = StylePatch {
        line_below: Some(true),
        ..StylePatch::default()
    }
    .apply(Some(current))
    .unwrap();
    assert_eq!(
        s,
        VisualStyle {
            line_below: true,
            ..current
        }
    );
    let none = StylePatch::default().apply(None).unwrap();
    assert_eq!(
        (none.left_indent, none.bracket, none.line_above),
        (0, 0, false)
    );
    for p in [
        StylePatch {
            left_indent: Some(16),
            ..StylePatch::default()
        },
        StylePatch {
            right_indent: Some(200),
            ..StylePatch::default()
        },
        StylePatch {
            bracket: Some(128),
            ..StylePatch::default()
        },
    ] {
        assert!(p.apply(Some(current)).is_err(), "{p:?}");
    }
}

#[test]
fn mapping_validation_lists_allowed_fields() {
    let empty = MappingFields::default()
        .validate(MappingKind::Midi)
        .unwrap_err();
    assert_eq!(empty.code, "invalid_argument");
    assert!(empty.message.contains("channel"), "{}", empty.message);
    let cur = empty.current.unwrap();
    assert_eq!(cur["kind"], "midi");
    assert!(
        cur["allowed_fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "cc")
    );

    let wrong = MappingFields {
        input: Some(1),
        ..Default::default()
    }
    .validate(MappingKind::Midi)
    .unwrap_err();
    assert!(wrong.message.contains("input"), "{}", wrong.message);
    assert!(wrong.message.contains("allowed"), "{}", wrong.message);
    assert_eq!(wrong.current.unwrap()["kind"], "midi");
}
