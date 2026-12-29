//! `on:` of a native file: which events start its pipeline.
//!
//! The key may be a job too, as any other name at the top level of the file is one,
//! and what it stands before tells them apart: a job is a block with a `script`.

use std::fmt;

use indexmap::IndexMap;
use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

use crate::config::JobConfig;
use crate::gitea_actions::is_without_a_source;
use rg_core::ci::{PIPELINE_EVENTS, RELEASE_EVENT, WORKFLOW_DISPATCH_EVENT};
use rg_core::pull_request::ci::PULL_REQUEST_EVENT;

pub(crate) const KEY: &str = "on";

/// The events that a native file may name.
pub(crate) const EVENTS: [&str; 4] = [
    "push",
    PULL_REQUEST_EVENT,
    WORKFLOW_DISPATCH_EVENT,
    "merge_group",
];

/// Which events start the pipeline of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StartedBy {
    /// The file does not say: every event except pull requests (whose head had
    /// the same pipeline when pushed) and releases (Actions-only).
    Unsaid,
    Named {
        events: Vec<String>,
        /// Those of them that GitHub has and nothing emits here.
        without_a_source: Vec<String>,
    },
}

impl StartedBy {
    /// What the file `yaml` says of it, whatever its jobs are.
    pub(crate) fn read(file: &str, yaml: &str) -> Result<Self, String> {
        let top: Top = rg_core::yaml::from_str(yaml)
            .map_err(|error| format!("failed to parse {file}: {error}"))?;
        Self::of(top.on).map_err(|reason| format!("{file}: {reason}"))
    }

    fn of(value: Value) -> Result<Self, String> {
        let names = match value {
            Value::Absent | Value::Job => return Ok(Self::Unsaid),
            Value::Names(names) if names.is_empty() => {
                return Err(format!("`on:` names no event; {}", known()))
            }
            Value::Names(names) => names,
            Value::Name(name) => vec![name],
            Value::Block => {
                return Err(format!(
                    "`on:` is a block without a `script`, so it is no job; {}. Filters of an \
                     event are only for Actions workflows: a job here has `only:` and `if:`",
                    known()
                ))
            }
            Value::Other => return Err(format!("`on:` is no name of an event; {}", known())),
        };
        let mut events: Vec<String> = Vec::with_capacity(names.len());
        for name in names {
            if events.contains(&name) {
                return Err(format!("`on:` names {name} twice"));
            }
            if !EVENTS.contains(&name.as_str()) && !is_without_a_source(&name) {
                let known_to_actions = PIPELINE_EVENTS.contains(&name.as_str());
                let of_actions = known_to_actions || name == "workflow_call";
                let what = if of_actions {
                    "is only for Actions workflows"
                } else {
                    "is unknown"
                };
                return Err(format!("the event {name} in `on:` {what}; {}", known()));
            }
            events.push(name);
        }
        let without_a_source = events.iter().filter(|name| is_without_a_source(name));
        Ok(Self::Named {
            without_a_source: without_a_source.cloned().collect(),
            events,
        })
    }

    pub(crate) fn is(&self, event: &str) -> bool {
        match self {
            Self::Unsaid => event != PULL_REQUEST_EVENT && event != RELEASE_EVENT,
            Self::Named { events, .. } => events.iter().any(|name| name == event),
        }
    }

    /// Whether `file` runs for `event` and activity type `action`: native files
    /// have no `types:` filter, so they honour the same default activity-type
    /// set as Actions (notably excluding `ready_for_review` on `pull_request`),
    /// while preserving `Unsaid` and unknown-action (`None`) retries.
    pub(crate) fn matches_event_action(&self, event: &str, action: Option<&str>) -> bool {
        self.is(event) && crate::trigger_rules::action_matches_filter(event, None, action)
    }

    /// Why `event` (with optional `action`) does not start `file`.
    pub(crate) fn why_not_action(&self, file: &str, event: &str, action: Option<&str>) -> String {
        if self.is(event) {
            if let Some(action) = action.filter(|a| !a.is_empty()) {
                return format!(
                    "{file} does not run for {event} action {action} (native files only run for \
                     default {event} activity types)"
                );
            }
        }
        self.why_not(file, event)
    }

    /// Why `event` does not start `file`.
    pub(crate) fn why_not(&self, file: &str, event: &str) -> String {
        match self {
            Self::Unsaid if event == RELEASE_EVENT => {
                format!("{file} has no `on:`, and {event} is only for Actions workflows")
            }
            Self::Unsaid => format!(
                "{file} has no `on:`, and {event} does not start such a file; `on: [push, \
                 {event}]` names both"
            ),
            Self::Named {
                events,
                without_a_source,
            } if events.len() == without_a_source.len() => never(file, "does not run", events),
            Self::Named { events, .. } => format!(
                "{file} is not started by {event}: its `on:` names only {}",
                events.join(", ")
            ),
        }
    }

    /// What there is to tell of a file that runs and names an event that never comes.
    pub(crate) fn note(&self, file: &str) -> Option<String> {
        match self {
            Self::Named {
                without_a_source, ..
            } if !without_a_source.is_empty() => Some(never(
                file,
                "does not run for all of its events",
                without_a_source,
            )),
            _ => None,
        }
    }
}

fn never(file: &str, runs: &str, events: &[String]) -> String {
    format!(
        "{file} {runs}: Plombir Git never starts a pipeline for {}. It does for {}.",
        events.join(", "),
        EVENTS.join(", ")
    )
}

fn known() -> String {
    format!(
        "write it as `on: [{}]` or with some of these",
        EVENTS.join(", ")
    )
}

#[derive(serde::Deserialize)]
struct Top {
    #[serde(default)]
    on: Value,
}

/// What stands behind the key.
#[derive(Default)]
enum Value {
    #[default]
    Absent,
    Job,
    Name(String),
    Names(Vec<String>),
    /// A block that is no job.
    Block,
    Other,
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ValueVisitor)
    }
}

struct ValueVisitor;

impl<'de> Visitor<'de> for ValueVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the name of an event, a list of them, or a job")
    }

    fn visit_str<E>(self, name: &str) -> Result<Value, E> {
        Ok(Value::Name(name.to_owned()))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<Value, A::Error> {
        let (mut names, mut is_of_names) = (Vec::new(), true);
        while let Some(item) = list.next_element::<Value>()? {
            match item {
                Value::Name(name) => names.push(name),
                _ => is_of_names = false,
            }
        }
        Ok(if is_of_names {
            Value::Names(names)
        } else {
            Value::Other
        })
    }

    fn visit_map<A: MapAccess<'de>>(self, mut block: A) -> Result<Value, A::Error> {
        let mut is_job = false;
        while let Some((key, _)) = block.next_entry::<String, IgnoredAny>()? {
            is_job |= key == "script";
        }
        Ok(if is_job { Value::Job } else { Value::Block })
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Other)
    }

    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Other)
    }

    fn visit_some<D: Deserializer<'de>>(self, inner: D) -> Result<Value, D::Error> {
        Value::deserialize(inner)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Value, E> {
        Ok(Value::Other)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Value, E> {
        Ok(Value::Other)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Value, E> {
        Ok(Value::Other)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Value, E> {
        Ok(Value::Other)
    }
}

/// The jobs of a file: every key that is left, without an `on:` that names events.
pub(crate) fn jobs<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<IndexMap<String, JobConfig>, D::Error> {
    struct Jobs;

    impl<'de> Visitor<'de> for Jobs {
        type Value = IndexMap<String, JobConfig>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("jobs by their names")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut top: A) -> Result<Self::Value, A::Error> {
            let mut jobs = IndexMap::new();
            while let Some(name) = top.next_key::<String>()? {
                if name != KEY {
                    jobs.insert(name, top.next_value()?);
                } else if let JobOrNot(Some(job)) = top.next_value()? {
                    jobs.insert(name, job);
                }
            }
            Ok(jobs)
        }
    }

    deserializer.deserialize_map(Jobs)
}

/// The job behind [`KEY`], unless that is something else.
struct JobOrNot(Option<JobConfig>);

impl<'de> Deserialize<'de> for JobOrNot {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Job;

        impl<'de> Visitor<'de> for Job {
            type Value = JobOrNot;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a job, or the events that start the file")
            }

            fn visit_map<A: MapAccess<'de>>(self, block: A) -> Result<JobOrNot, A::Error> {
                JobConfig::deserialize(serde::de::value::MapAccessDeserializer::new(block))
                    .map(|job| JobOrNot(Some(job)))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<JobOrNot, A::Error> {
                while list.next_element::<IgnoredAny>()?.is_some() {}
                Ok(JobOrNot(None))
            }

            fn visit_str<E>(self, _: &str) -> Result<JobOrNot, E> {
                Ok(JobOrNot(None))
            }
        }

        deserializer.deserialize_any(Job)
    }
}
