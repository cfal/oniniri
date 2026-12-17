//! Shared Power panel presentation for native display modes.
use crate::model::{Action, Command, Item, Service};
use std::collections::BTreeMap;

pub(super) fn round_hz(mhz: u32) -> u32 {
    (f64::from(mhz) / 1000.0).round() as u32
}

const RATE_ACTIVE_BACKGROUND: u32 = 0x63e1a2;
const RATE_ACTIVE_FOREGROUND: u32 = 0x10151c;

fn precise_hz(mhz: u32) -> String {
    let whole = mhz / 1000;
    let fraction = mhz % 1000;
    if fraction == 0 {
        format!("{whole}")
    } else {
        let mut digits = format!("{fraction:03}");
        while digits.ends_with('0') {
            digits.pop();
        }
        format!("{whole}.{digits}")
    }
}

/// Both backends supply sorted, unique rates for the current resolution.
pub(super) fn buttons(epoch: u64, connector: &str, current: u32, rates: &[u32]) -> Vec<Item> {
    let mut rounded_counts: BTreeMap<u32, usize> = BTreeMap::new();
    for &mhz in rates {
        *rounded_counts.entry(round_hz(mhz)).or_default() += 1;
    }
    rates
        .iter()
        .copied()
        .map(|mhz| {
            let active = mhz == current;
            let rounded = round_hz(mhz);
            let hz = if rounded_counts.get(&rounded).copied().unwrap_or(0) > 1 {
                precise_hz(mhz)
            } else {
                rounded.to_string()
            };
            let label = format!("{hz} Hz");
            let mut item = Item {
                id: format!("rate-{}-{mhz}", connector),
                text: label.clone(),
                tooltip: if active {
                    format!("Active refresh rate on {}: {label}", connector)
                } else {
                    format!("Set {} to {label}", connector)
                },
                left: Action::Send({
                    let mut cmd =
                        Command::new(Service::Desktop, "set-rate", format!("{connector},{mhz}"));
                    cmd.epoch = epoch;
                    cmd
                }),
                ..Default::default()
            };
            if active {
                item.background = Some(RATE_ACTIVE_BACKGROUND);
                item.foreground = Some(RATE_ACTIVE_FOREGROUND);
            }
            item
        })
        .collect()
}
