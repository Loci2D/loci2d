use std::collections::{BTreeMap, BTreeSet};

pub type Generation = (String, u64, u64);

pub struct Record<'a>(BTreeMap<&'a str, &'a str>);

impl<'a> Record<'a> {
    pub fn parse(mut text: &'a str) -> Result<Self, &'static str> {
        let mut fields = BTreeMap::new();
        while !text.is_empty() {
            let (name, rest) = text.split_once('=').ok_or("field lacks an equals sign")?;
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'_')
            {
                return Err("malformed audit field name");
            }
            let (value, remaining) = if let Some(quoted) = rest.strip_prefix('"') {
                quoted.split_once('"').ok_or("unterminated audit field")?
            } else {
                rest.split_at(rest.find(' ').unwrap_or(rest.len()))
            };
            if value.is_empty() || !remaining.is_empty() && !remaining.starts_with(' ') {
                return Err("malformed audit field value");
            }
            if fields.insert(name, value).is_some() {
                return Err("duplicate audit field");
            }
            text = remaining.trim_start();
        }
        let record = Self(fields);
        record.generation()?;
        for field in [
            "map",
            "reason",
            "ticks_executed",
            "final_tick",
            "no_verifiable_ticks",
            "last_persisted_checkpoint_tick",
            "replay_final_write",
            "replay_failures",
            "telemetry_final_write",
            "telemetry_failures",
            "csv_final_write",
            "csv_failures",
            "capture",
            "started_at_utc_ms",
            "finished_at_utc_ms",
        ] {
            if record.optional(field).is_none() {
                return Err("required audit field missing");
            }
        }
        Ok(record)
    }

    pub fn optional(&self, field: &str) -> Option<&'a str> {
        self.0.get(field).copied()
    }

    #[allow(dead_code)] // The binary test also validates individual output fields.
    pub fn field(&self, field: &str) -> &'a str {
        self.optional(field)
            .unwrap_or_else(|| panic!("missing audit field {field}"))
    }

    pub fn generation(&self) -> Result<Generation, &'static str> {
        let run = self.optional("server_run_id").ok_or("missing run ID")?;
        let number = |field| {
            let value = self
                .optional(field)
                .ok_or("missing numeric generation field")?;
            value
                .parse::<u64>()
                .ok()
                .filter(|&n| n > 0)
                .ok_or("invalid numeric generation field")
        };
        Ok((run.to_owned(), number("match_seq")?, number("room_id")?))
    }
}

pub fn audit_records(text: &str) -> Result<Vec<Record<'_>>, &'static str> {
    text.lines()
        .filter_map(|line| line.split_once("[RoomOutcome]").map(|(_, fields)| fields))
        .map(|fields| Record::parse(fields.strip_prefix(' ').ok_or("malformed audit record")?))
        .collect()
}

pub fn reconcile(
    expected: &BTreeSet<Generation>,
    observed: impl IntoIterator<Item = Generation>,
) -> Result<(), &'static str> {
    let mut counts = BTreeMap::new();
    for key in observed {
        *counts.entry(key).or_insert(0) += 1;
    }
    if counts.values().any(|&count| count != 1) {
        return Err("duplicate generation");
    }
    if counts.keys().cloned().collect::<BTreeSet<_>>() != *expected {
        return Err("missing or unexpected generation");
    }
    Ok(())
}
