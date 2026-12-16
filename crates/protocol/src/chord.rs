use super::MAX_KEY_CHORD_STEPS;
use serde::{
    de::{Error, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeyChordStep {
    pub scancode: u16,
    pub extended: bool,
    pub pressed: bool,
    pub virtual_key: Option<u16>,
}

pub(super) fn deserialize_steps<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Vec<KeyChordStep>, D::Error> {
    struct Steps;
    impl<'de> Visitor<'de> for Steps {
        type Value = Vec<KeyChordStep>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a bounded key chord")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut steps = Vec::with_capacity(MAX_KEY_CHORD_STEPS);
            while let Some(step) = seq.next_element()? {
                if steps.len() == MAX_KEY_CHORD_STEPS {
                    return Err(A::Error::custom("too many key chord steps"));
                }
                steps.push(step);
            }
            Ok(steps)
        }
    }
    input.deserialize_seq(Steps)
}

/// A chord presses distinct physical keys and releases them in reverse.
/// Check both representations so a virtual-key alias cannot conceal SAS.
pub fn is_forbidden_key_chord(steps: &[KeyChordStep]) -> bool {
    if steps.is_empty() || steps.len() > MAX_KEY_CHORD_STEPS || !steps.len().is_multiple_of(2) {
        return true;
    }
    let (downs, ups) = steps.split_at(steps.len() / 2);
    let (mut ctrl, mut alt, mut delete) = (false, false, false);
    for (i, (down, up)) in downs.iter().zip(ups.iter().rev()).enumerate() {
        if !down.pressed
            || up.pressed
            || down.scancode != up.scancode
            || down.extended != up.extended
            || down.virtual_key != up.virtual_key
            || (down.scancode == 0 && down.virtual_key.is_none())
            || downs[..i]
                .iter()
                .any(|key| key.scancode == down.scancode && key.extended == down.extended)
        {
            return true;
        }
        ctrl |=
            down.scancode & 0xff == 0x1d || matches!(down.virtual_key, Some(0x11 | 0xa2 | 0xa3));
        alt |= down.scancode & 0xff == 0x38 || matches!(down.virtual_key, Some(0x12 | 0xa4 | 0xa5));
        delete |= down.scancode & 0xff == 0x53 || down.virtual_key == Some(0x2e);
    }
    ctrl && alt && delete
}
