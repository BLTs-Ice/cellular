//! Device-independent boot settings, in the order observed on D211.
//! The cold preparation pass sends a subset before the service takes over.
use crate::ari::{tv, Key, Radio};
type Setting = (Key, bool, &'static [(u16, &'static str)]);
const SETTINGS: &[Setting] = &[
    ((18, 264), true, &[(1, "00000000"), (2, "01000000")]),
    ((61, 259), true, &[(1, "02040080")]),
    ((61, 282), true, &[(1, "02040080")]),
    ((61, 262), true, &[(1, "b80b0000")]),
    (
        (61, 260),
        true,
        &[(1, "e8030000"), (2, "e8030000"), (3, "ff7f0000")],
    ),
    ((61, 266), true, &[(1, "01000000")]),
    ((61, 268), true, &[(1, "01000000")]),
    ((7, 264), true, &[(1, "00000000")]),
    ((7, 278), true, &[(2, "00000000")]),
    ((7, 275), true, &[(1, "00000000"), (5, "00000000")]),
    ((7, 274), true, &[(1, "00000000"), (2, "02000000")]),
    (
        (3, 307),
        false,
        &[(1, "00000000"), (3, "00"), (5, "00"), (6, "000000000000")],
    ),
    (
        (15, 257),
        true,
        &[(1, "00000000"), (3, "01000000"), (4, "0500")],
    ),
    (
        (10, 260),
        true,
        &[
            (1, "00000000"),
            (3, "00000000"),
            (5, "01000000"),
            (6, "03000000"),
            (7, "00000000"),
            (9, "01000000"),
            (10, "03000000"),
        ],
    ),
    (
        (10, 257),
        true,
        &[(1, "00000000"), (3, "01000000"), (4, "01000000")],
    ),
    ((61, 277), false, &[(1, "01000000")]),
    ((61, 276), false, &[]),
    ((61, 278), false, &[]),
    ((61, 281), false, &[(1, "01000000")]),
];
pub fn settings(radio: &mut impl Radio, early: bool) {
    for &(key, cold, items) in SETTINGS {
        if early && !cold {
            continue;
        }
        let version = u8::from(!matches!(key.0, 18 | 61));
        let fields = items
            .iter()
            .map(|&(id, data)| {
                tv(
                    id,
                    hex::decode(data).expect("constant modem setting"),
                    version,
                )
            })
            .collect();
        if radio.request(key, fields, 3.0).is_err() {
            eprintln!("cellular setting {}-{} unavailable", key.0, key.1);
        }
    }
}
