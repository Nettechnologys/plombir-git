//! `strategy.matrix` of an Actions job: what it spells, and the variants it
//! expands to.
//!
//! A matrix is a mapping of dimensions plus GitHub's two adjustments,
//! `exclude` and `include`, and any part of it — or the whole of it — may be an
//! expression: one over the inputs, the variables and the event of the run
//! ([`MatrixExpression`]), which has its value when the graph is written, or
//! `${{ fromJSON(needs.<job>.outputs.<name>) }}`. A matrix that reads a needed
//! job's outputs cannot be expanded when the workflow is read: the pipeline
//! graph carries the job as one placeholder, and the variants are written when
//! the stage it is in is reached (see `expand_deferred_matrix` in `lib.rs`).
//! Both paths expand with [`combinations`], so a matrix means the same thing
//! whichever of them it took.

use std::collections::{BTreeMap, BTreeSet};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::budget::Budget;

/// GitHub's cap on the variants one matrix job expands to.
pub(crate) const MAX_MATRIX_VARIANTS: usize = 256;

/// A matrix mapping in the order it is written in. The order of the variants is
/// made of it, as on GitHub: they go through the values of the last dimension
/// first.
pub(crate) type Matrix = IndexMap<String, Value>;

/// What stands where a matrix does, read without losing its order: the mapping of
/// a [`Value`] is sorted by its keys.
pub(crate) enum Written {
    Mapping(Matrix),
    Other(Value),
}

impl Written {
    /// [`MatrixSpec::parse`].
    pub(crate) fn spec(&self) -> Result<MatrixSpec, (String, String)> {
        match self {
            Self::Mapping(entries) => MatrixSpec::of_entries(entries),
            Self::Other(value) => MatrixSpec::parse(value),
        }
    }
}

impl<'de> Deserialize<'de> for Written {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Read;

        impl<'de> serde::de::Visitor<'de> for Read {
            type Value = Written;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a matrix")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut entries: A,
            ) -> Result<Written, A::Error> {
                let mut matrix = Matrix::new();
                while let Some((key, value)) = entries.next_entry()? {
                    matrix.insert(key, value);
                }
                Ok(Written::Mapping(matrix))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut items: A,
            ) -> Result<Written, A::Error> {
                let mut list = Vec::new();
                while let Some(item) = items.next_element()? {
                    list.push(item);
                }
                Ok(Written::Other(Value::Array(list)))
            }

            fn visit_str<E>(self, text: &str) -> Result<Written, E> {
                Ok(Written::Other(text.into()))
            }

            fn visit_bool<E>(self, value: bool) -> Result<Written, E> {
                Ok(Written::Other(value.into()))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Written, E> {
                Ok(Written::Other(value.into()))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Written, E> {
                Ok(Written::Other(value.into()))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Written, E> {
                Ok(Written::Other(value.into()))
            }

            fn visit_unit<E>(self) -> Result<Written, E> {
                Ok(Written::Other(Value::Null))
            }

            fn visit_none<E>(self) -> Result<Written, E> {
                Ok(Written::Other(Value::Null))
            }

            fn visit_some<D: serde::Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Written, D::Error> {
                Written::deserialize(deserializer)
            }
        }

        deserializer.deserialize_any(Read)
    }
}

/// `needs.<job>.outputs.<output>`, as `fromJSON(…)` reads it. `job` is the id
/// the needing job's own file uses, which `needs_aliases` maps to the job in
/// the pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NeedsOutput {
    pub(crate) job: String,
    pub(crate) output: String,
}

impl std::fmt::Display for NeedsOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "needs.{}.outputs.{}", self.job, self.output)
    }
}

/// `${{ … }}` in the place of a matrix or of an entry of one, which reads what is
/// known when the run starts: `fromJSON(inputs.x)`, `fromJSON(vars.X)`.
///
/// Every reader of the workflow fills in the names it has a value for, each as a
/// literal, and [`Self::settle`] evaluates what they leave. A value that makes no
/// matrix is this run's and not the file's: the one job fails for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct MatrixExpression {
    /// What the file has between the braces.
    written: String,
    /// The same, with the values filled in so far.
    pub(crate) reading: String,
    /// What it came to, or why it came to nothing.
    value: Option<Result<Value, String>>,
    /// The keys of that value in the order they were written in, if it is a
    /// mapping.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    order: Vec<String>,
}

impl MatrixExpression {
    /// The expression `text` is and nothing beside it, if it reads only what a
    /// run has when it starts.
    fn parse(text: &str) -> Option<Self> {
        let inner = rg_process::ci_condition::whole_expression(text)?;
        let written = rg_process::ci_condition::dotted(inner).into_owned();
        crate::gitea_actions::validate_run_expression(&written).ok()?;
        Some(Self {
            reading: written.clone(),
            written,
            value: None,
            order: Vec::new(),
        })
    }

    /// Evaluate it, every name but those of `context` having been filled in.
    pub(crate) fn settle(
        &mut self,
        context: &std::collections::HashMap<String, String>,
        budget: &Budget,
    ) {
        let value = rg_process::ci_condition::evaluate_value(&self.reading, context)
            .map_err(|error| format!("{error:#}"))
            .and_then(|(value, order)| {
                budget.text(value.to_string().len())?;
                self.order = order;
                Ok(value)
            });
        // Nobody reads it again, and it may hold what `value` holds.
        self.reading.clear();
        self.value = Some(value);
    }

    fn read(&self) -> Result<Value, String> {
        match &self.value {
            Some(Ok(value)) => Ok(value.clone()),
            Some(Err(reason)) => Err(format!("{self}: {reason}")),
            None => Err(format!("{self} has no value")),
        }
    }

    fn read_in_order(&self) -> Result<Written, String> {
        Ok(match self.read()? {
            Value::Object(mut entries) => {
                let written = self.order.iter();
                let mut matrix = written
                    .filter_map(|key| entries.remove_entry(key))
                    .collect::<Matrix>();
                matrix.extend(entries);
                Written::Mapping(matrix)
            }
            other => Written::Other(other),
        })
    }
}

impl std::fmt::Display for MatrixExpression {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "`{}`", self.written)
    }
}

/// One entry of a matrix mapping — a dimension, `include` or `exclude`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MatrixEntry {
    /// Written in the file.
    Value(Value),
    /// `${{ fromJSON(needs.<job>.outputs.<output>) }}`.
    FromNeeds(NeedsOutput),
    /// `${{ fromJSON(inputs.<name>) }}`.
    FromRun(MatrixExpression),
}

impl MatrixEntry {
    fn parse(text: &str) -> Option<Self> {
        from_json_expression(text)
            .map(Self::FromNeeds)
            .or_else(|| MatrixExpression::parse(text).map(Self::FromRun))
    }
}

/// A job's `strategy.matrix` as the file spells it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MatrixSpec {
    /// `matrix: ${{ fromJSON(needs.<job>.outputs.<output>) }}`.
    Whole(NeedsOutput),
    /// `matrix: ${{ fromJSON(inputs.<name>) }}`.
    WholeFromRun(MatrixExpression),
    /// A mapping, in the order of the file.
    Entries(IndexMap<String, MatrixEntry>),
}

impl MatrixSpec {
    /// Read `strategy.matrix`. `Err` is the reason, for the caller to put
    /// behind the job and the path.
    pub(crate) fn parse(raw: &Value) -> Result<Self, (String, String)> {
        match raw {
            Value::String(text) => match MatrixEntry::parse(text) {
                Some(MatrixEntry::FromNeeds(reference)) => Ok(Self::Whole(reference)),
                Some(MatrixEntry::FromRun(expression)) => Ok(Self::WholeFromRun(expression)),
                _ => Err((String::new(), from_json_refusal(text))),
            },
            Value::Object(entries) => Self::of_entries(entries),
            _ => Err((
                String::new(),
                "must be a mapping, or `${{ fromJSON(…) }}`".into(),
            )),
        }
    }

    fn of_entries<'e>(
        entries: impl IntoIterator<Item = (&'e String, &'e Value)>,
    ) -> Result<Self, (String, String)> {
        let mut parsed = IndexMap::new();
        for (key, value) in entries {
            let entry = match value {
                Value::String(text) => MatrixEntry::parse(text)
                    .ok_or_else(|| (format!(".{key}"), from_json_refusal(text)))?,
                value => {
                    check_entry(key, value)
                        .map_err(|(at, reason)| (format!(".{key}{at}"), reason))?;
                    MatrixEntry::Value(value.clone())
                }
            };
            parsed.insert(key.clone(), entry);
        }
        Ok(Self::Entries(parsed))
    }

    /// The expressions this matrix reads the run with.
    pub(crate) fn expressions(&self) -> Vec<&MatrixExpression> {
        match self {
            Self::Whole(_) => Vec::new(),
            Self::WholeFromRun(expression) => vec![expression],
            Self::Entries(entries) => entries
                .values()
                .filter_map(|entry| match entry {
                    MatrixEntry::FromRun(expression) => Some(expression),
                    MatrixEntry::Value(_) | MatrixEntry::FromNeeds(_) => None,
                })
                .collect(),
        }
    }

    /// [`Self::expressions`], to fill in.
    pub(crate) fn expressions_mut(&mut self) -> Vec<&mut MatrixExpression> {
        match self {
            Self::Whole(_) => Vec::new(),
            Self::WholeFromRun(expression) => vec![expression],
            Self::Entries(entries) => entries
                .values_mut()
                .filter_map(|entry| match entry {
                    MatrixEntry::FromRun(expression) => Some(expression),
                    MatrixEntry::Value(_) | MatrixEntry::FromNeeds(_) => None,
                })
                .collect(),
        }
    }

    /// The needed jobs' outputs this matrix reads; empty when it is all in
    /// the file.
    pub(crate) fn needs_outputs(&self) -> Vec<&NeedsOutput> {
        match self {
            Self::Whole(reference) => vec![reference],
            Self::WholeFromRun(_) => Vec::new(),
            Self::Entries(entries) => entries
                .values()
                .filter_map(|entry| match entry {
                    MatrixEntry::FromNeeds(reference) => Some(reference),
                    MatrixEntry::Value(_) | MatrixEntry::FromRun(_) => None,
                })
                .collect(),
        }
    }

    /// [`Self::texts_mut`], to read.
    pub(crate) fn texts(&self) -> Vec<&String> {
        fn collect<'v>(value: &'v Value, texts: &mut Vec<&'v String>) {
            match value {
                Value::String(text) => texts.push(text),
                Value::Array(items) => items.iter().for_each(|item| collect(item, texts)),
                Value::Object(fields) => fields.values().for_each(|field| collect(field, texts)),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        if let Self::Entries(entries) = self {
            for entry in entries.values() {
                if let MatrixEntry::Value(value) = entry {
                    collect(value, &mut texts);
                }
            }
        }
        texts
    }

    /// Put the value `typed` has for a string of the file in its place.
    pub(crate) fn type_values(&mut self, typed: impl Fn(&str) -> Option<Value>) {
        fn walk(value: &mut Value, typed: &impl Fn(&str) -> Option<Value>) {
            match value {
                Value::String(text) => {
                    if let Some(found) = typed(text) {
                        *value = found;
                    }
                }
                Value::Array(items) => items.iter_mut().for_each(|item| walk(item, typed)),
                Value::Object(fields) => {
                    fields.values_mut().for_each(|field| walk(field, typed));
                }
                _ => {}
            }
        }
        if let Self::Entries(entries) = self {
            for entry in entries.values_mut() {
                if let MatrixEntry::Value(value) = entry {
                    walk(value, &typed);
                }
            }
        }
    }

    /// Every string written in the file, where an expression may stand. The
    /// keys are names, and an entry read from an output is not in the file.
    pub(crate) fn texts_mut(&mut self) -> Vec<&mut String> {
        fn collect<'v>(value: &'v mut Value, texts: &mut Vec<&'v mut String>) {
            match value {
                Value::String(text) => texts.push(text),
                Value::Array(items) => items.iter_mut().for_each(|item| collect(item, texts)),
                Value::Object(fields) => {
                    fields.values_mut().for_each(|field| collect(field, texts))
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        if let Self::Entries(entries) = self {
            for entry in entries.values_mut() {
                if let MatrixEntry::Value(value) = entry {
                    collect(value, &mut texts);
                }
            }
        }
        texts
    }

    /// The matrix as one mapping, each `fromJSON` replaced by what
    /// `outputs` says the needed job left. `Err` names what could not be read.
    pub(crate) fn resolve(
        &self,
        outputs: impl Fn(&NeedsOutput) -> Option<String>,
    ) -> Result<Matrix, String> {
        fn read<T: serde::de::DeserializeOwned>(
            reference: &NeedsOutput,
            text: Option<String>,
        ) -> Result<T, String> {
            let text = text.unwrap_or_default();
            if text.trim().is_empty() {
                return Err(format!(
                    "`{reference}` is empty, so `fromJSON` has nothing to read"
                ));
            }
            serde_json::from_str(&text)
                .map_err(|error| format!("`{reference}` is not JSON: {error}"))
        }
        let whole = |source: String, value: Written| match value {
            Written::Mapping(entries) => {
                for (key, value) in &entries {
                    check_entry(key, value)
                        .map_err(|(at, reason)| format!("{source} → {key}{at} {reason}"))?;
                }
                Ok(entries)
            }
            Written::Other(_) => Err(format!(
                "{source} must be a JSON object of matrix dimensions"
            )),
        };
        match self {
            Self::Whole(reference) => whole(
                format!("`{reference}`"),
                read(reference, outputs(reference))?,
            ),
            Self::WholeFromRun(expression) => {
                whole(expression.to_string(), expression.read_in_order()?)
            }
            Self::Entries(entries) => {
                let mut resolved = Matrix::new();
                for (key, entry) in entries {
                    let (source, value) = match entry {
                        MatrixEntry::Value(value) => {
                            resolved.insert(key.clone(), value.clone());
                            continue;
                        }
                        MatrixEntry::FromNeeds(reference) => (
                            format!("`{reference}`"),
                            read(reference, outputs(reference))?,
                        ),
                        MatrixEntry::FromRun(expression) => {
                            (expression.to_string(), expression.read()?)
                        }
                    };
                    check_entry(key, &value)
                        .map_err(|(at, reason)| format!("{source} for {key}{at} {reason}"))?;
                    resolved.insert(key.clone(), value);
                }
                Ok(resolved)
            }
        }
    }
}

/// `${{ fromJSON(needs.<job>.outputs.<name>) }}` and nothing else around it.
/// GitHub's function names ignore case.
fn from_json_expression(text: &str) -> Option<NeedsOutput> {
    let inner = rg_process::ci_condition::whole_expression(text)?;
    let (function, rest) = inner.split_once('(')?;
    if !function.trim().eq_ignore_ascii_case("fromjson") {
        return None;
    }
    let argument = rest.strip_suffix(')')?.trim();
    match rg_process::ci_steps::RuntimeKey::parse(argument)? {
        rg_process::ci_steps::RuntimeKey::NeedsOutput { job, name } => {
            Some(NeedsOutput { job, output: name })
        }
        _ => None,
    }
}

fn from_json_refusal(text: &str) -> String {
    format!(
        "`{text}` is not a matrix this engine can read: a list in the file, \
         `${{{{ fromJSON(needs.<job>.outputs.<name>) }}}}`, or an expression over `inputs.*`, \
         `github.event.inputs.*`, `vars.*` and `github.*` such as `${{{{ fromJSON(inputs.<name>) }}}}`"
    )
}

/// A scalar a matrix value may be: one that has a string form for the job's
/// `MATRIX_*` variable.
fn scalar(value: &Value) -> bool {
    matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_))
}

/// One entry of a matrix mapping: a dimension is a list of scalars, `include`
/// and `exclude` lists of mappings of scalars. `Err` is (path below the key,
/// reason).
fn check_entry(key: &str, value: &Value) -> Result<(), (String, String)> {
    let Value::Array(items) = value else {
        let what = if matches!(key, "include" | "exclude") {
            "a list of mappings"
        } else {
            "a list of strings, numbers, or booleans"
        };
        return Err((String::new(), format!("must be {what}")));
    };
    for (index, item) in items.iter().enumerate() {
        if matches!(key, "include" | "exclude") {
            let Value::Object(fields) = item else {
                return Err((format!("[{index}]"), "must be a mapping".into()));
            };
            for (field, value) in fields {
                if !scalar(value) {
                    return Err((
                        format!("[{index}].{field}"),
                        "must be a string, number, or boolean".into(),
                    ));
                }
            }
        } else if !scalar(item) {
            return Err((
                format!("[{index}]"),
                "must be a string, number, or boolean".into(),
            ));
        }
    }
    Ok(())
}

/// The string form a matrix value takes in a job name and a variable.
pub(crate) fn value_string(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        other => other.to_string(),
    }
}

/// One variant: its coordinates in the order the variant is labelled with, which
/// is that of the names. A branch may ask for a check of that label, so it does not
/// follow the file.
pub(crate) type Combination = Vec<(String, Value)>;

/// The type of a matrix value as a condition is told of it
/// ([`rg_process::ci_condition::matrix_type_entry`]).
pub(crate) fn value_type(value: &Value) -> &'static str {
    match value {
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        _ => "string",
    }
}

/// Expand a matrix mapping the way GitHub does.
///
/// - The dimensions (every key but `include` / `exclude`) multiply out, the last
///   one written changing fastest.
/// - `exclude` drops each combination one of its entries matches — partly is
///   enough: every key the entry names has to agree.
/// - `include` adds each entry's keys to every original combination none of
///   whose dimension values it would overwrite; an entry that fits none
///   becomes a combination of its own. Values an earlier `include` added may
///   be overwritten; the dimensions never are.
///
/// `Err` is the reason the matrix has no expansion: a dimension with no
/// values, nothing left at all, or more than [`MAX_MATRIX_VARIANTS`].
pub(crate) fn combinations(matrix: &Matrix, budget: &Budget) -> Result<Vec<Combination>, String> {
    let list = |key: &str| -> Vec<&Value> {
        matrix
            .get(key)
            .and_then(Value::as_array)
            .map(|items| items.iter().collect())
            .unwrap_or_default()
    };
    let dimensions = matrix
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "include" | "exclude"))
        .map(|(key, _)| (key.as_str(), list(key)))
        .collect::<Vec<_>>();
    if let Some((key, _)) = dimensions.iter().find(|(_, values)| values.is_empty()) {
        return Err(format!("matrix dimension `{key}` has no values"));
    }

    let mut product: Vec<Combination> = if dimensions.is_empty() {
        Vec::new()
    } else {
        product(
            dimensions
                .iter()
                .map(|(key, values)| (*key, values.iter().copied())),
            MAX_MATRIX_VARIANTS * 4,
            budget,
        )?
    };

    let matches = |combination: &[(String, Value)], entry: &serde_json::Map<String, Value>| {
        entry.iter().all(|(key, value)| {
            combination
                .iter()
                .any(|(name, existing)| name == key && existing == value)
        })
    };
    for exclude in list("exclude") {
        if let Some(exclude) = exclude.as_object() {
            product.retain(|combination| !matches(combination, exclude));
        }
    }

    let original = dimensions
        .iter()
        .map(|(key, _)| *key)
        .collect::<BTreeSet<_>>();
    let mut extra = Vec::new();
    for include in list("include") {
        let Some(include) = include.as_object() else {
            continue;
        };
        let fields = include.iter().collect::<BTreeMap<_, _>>();
        let mut fitted = false;
        for combination in &mut product {
            let keeps_dimensions = fields.iter().all(|(key, value)| {
                !original.contains(key.as_str())
                    || combination
                        .iter()
                        .any(|(name, existing)| name == *key && *existing == **value)
            });
            if !keeps_dimensions {
                continue;
            }
            fitted = true;
            for (key, value) in &fields {
                budget.text(size_of_coordinate(key, value))?;
                match combination.iter_mut().find(|(name, _)| name == *key) {
                    Some((_, existing)) => *existing = (*value).clone(),
                    None => combination.push(((*key).clone(), (*value).clone())),
                }
            }
        }
        if !fitted {
            extra.push(
                fields
                    .into_iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect::<Vec<_>>(),
            );
        }
    }
    product.extend(extra);

    if product.is_empty() {
        return Err("matrix expands to no variant at all".into());
    }
    if product.len() > MAX_MATRIX_VARIANTS {
        return Err(format!(
            "matrix expands to {} variants; maximum is {MAX_MATRIX_VARIANTS}",
            product.len()
        ));
    }
    Ok(product)
}

/// What one coordinate of one variant takes.
fn size_of_coordinate(key: &str, value: &Value) -> usize {
    crate::budget::entry(key, value.as_str().unwrap_or_default())
}

/// Every combination of one value of each of `dimensions`, none of which is
/// empty, or the reason there are more than `most`. The budget is charged first:
/// a key and a value are written again for each combination they stand in, and
/// either may be as long as the file, or as what a job left.
pub(crate) fn product<'a, V>(
    dimensions: impl Iterator<Item = (&'a str, V)>,
    most: usize,
    budget: &Budget,
) -> Result<Vec<Combination>, String>
where
    V: Iterator<Item = &'a Value>,
{
    let dimensions = dimensions
        .map(|(key, values)| (key, values.collect::<Vec<_>>()))
        .collect::<Vec<_>>();
    let count = dimensions
        .iter()
        .try_fold(1usize, |total, (_, values)| total.checked_mul(values.len()))
        .filter(|count| *count <= most)
        .ok_or_else(|| {
            format!("matrix is too large to expand; maximum is {MAX_MATRIX_VARIANTS} variants")
        })?;
    for (key, values) in &dimensions {
        for value in values {
            budget.texts(size_of_coordinate(key, value), count / values.len())?;
        }
    }
    let mut product = vec![Combination::with_capacity(dimensions.len())];
    for (key, values) in dimensions {
        product = product
            .iter()
            .flat_map(|combination| {
                values.iter().map(move |value| {
                    let mut combination = combination.clone();
                    combination.push((key.to_owned(), (*value).clone()));
                    combination
                })
            })
            .collect();
    }
    for combination in &mut product {
        combination.sort_by(|(one, _), (other, _)| one.cmp(other));
    }
    Ok(product)
}

/// How a matrix job's variants run beside each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MatrixStrategy {
    /// A failed variant cancels the variants that have not finished.
    /// GitHub's default is `true`.
    pub(crate) fail_fast: bool,
    /// At most this many variants run at once.
    pub(crate) max_parallel: Option<u32>,
}

impl Default for MatrixStrategy {
    fn default() -> Self {
        Self {
            fail_fast: true,
            max_parallel: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expand(yaml: &str) -> Result<Vec<Vec<(String, String)>>, String> {
        let matrix: Matrix = rg_core::yaml::from_str(yaml).unwrap();
        combinations(&matrix, &Budget::default()).map(as_text)
    }

    fn as_text(combinations: Vec<Combination>) -> Vec<Vec<(String, String)>> {
        combinations
            .into_iter()
            .map(|combination| {
                combination
                    .into_iter()
                    .map(|(key, value)| (key, value_string(&value)))
                    .collect()
            })
            .collect()
    }

    fn pairs(combination: &[(&str, &str)]) -> Vec<(String, String)> {
        combination
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    /// GitHub's own worked example of `include`, from "Expanding or adding
    /// matrix configurations".
    #[test]
    fn include_follows_githubs_worked_example() {
        let expanded = expand(
            "fruit: [apple, pear]\nanimal: [cat, dog]\ninclude:\n  - color: green\n  - color: pink\n    animal: cat\n  - fruit: apple\n    shape: circle\n  - fruit: banana\n  - fruit: banana\n    animal: cat\n",
        )
        .unwrap();
        assert_eq!(
            expanded,
            [
                pairs(&[
                    ("animal", "cat"),
                    ("fruit", "apple"),
                    ("color", "pink"),
                    ("shape", "circle")
                ]),
                pairs(&[
                    ("animal", "dog"),
                    ("fruit", "apple"),
                    ("color", "green"),
                    ("shape", "circle")
                ]),
                pairs(&[("animal", "cat"), ("fruit", "pear"), ("color", "pink")]),
                pairs(&[("animal", "dog"), ("fruit", "pear"), ("color", "green")]),
                pairs(&[("fruit", "banana")]),
                pairs(&[("animal", "cat"), ("fruit", "banana")]),
            ]
        );
    }

    #[test]
    fn exclude_drops_partial_matches_before_include_runs() {
        let expanded = expand(
            "os: [linux, mac]\nnode: [18, 20]\nexclude:\n  - os: mac\n    node: 18\ninclude:\n  - os: mac\n    node: 18\n    experimental: true\n",
        )
        .unwrap();
        assert_eq!(
            expanded,
            [
                pairs(&[("node", "18"), ("os", "linux")]),
                pairs(&[("node", "20"), ("os", "linux")]),
                pairs(&[("node", "20"), ("os", "mac")]),
                pairs(&[("experimental", "true"), ("node", "18"), ("os", "mac")]),
            ],
            "an excluded combination comes back only as an include of its own"
        );
        assert_eq!(
            expand("os: [linux, mac]\nexclude:\n  - os: mac\n").unwrap(),
            [pairs(&[("os", "linux")])]
        );
    }

    #[test]
    fn a_matrix_of_includes_alone_is_its_entries() {
        assert_eq!(
            expand("include:\n  - os: linux\n  - os: mac\n    arch: arm64\n").unwrap(),
            [
                pairs(&[("os", "linux")]),
                pairs(&[("arch", "arm64"), ("os", "mac")])
            ]
        );
    }

    #[test]
    fn a_matrix_with_no_expansion_is_refused_by_reason() {
        assert_eq!(
            expand("os: []\n").unwrap_err(),
            "matrix dimension `os` has no values"
        );
        assert_eq!(
            expand("os: [linux]\nexclude:\n  - os: linux\n").unwrap_err(),
            "matrix expands to no variant at all"
        );
        let values = (0..17)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        assert_eq!(
            expand(&format!("a: [{values}]\nb: [{values}]\n")).unwrap_err(),
            "matrix expands to 289 variants; maximum is 256"
        );
        let include = (0..257)
            .map(|n| format!("  - n: {n}\n"))
            .collect::<String>();
        assert_eq!(
            expand(&format!("include:\n{include}")).unwrap_err(),
            "matrix expands to 257 variants; maximum is 256",
            "the cap counts what `include` adds"
        );
        let wide = (0..100)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        assert!(
            expand(&format!(
                "a: [{wide}]\nb: [{wide}]\nc: [{wide}]\nd: [{wide}]\n"
            ))
            .unwrap_err()
            .contains("too large to expand"),
            "a product far past the cap is refused before it is built"
        );
        let long = "x".repeat(400 * 1024);
        for matrix in [
            format!("a: [{wide}]\nb: [{long}]\n"),
            format!("a: [{wide}]\ninclude:\n  - note: {long}\n"),
        ] {
            let error = expand(&matrix).unwrap_err();
            assert!(error.contains("at most 32 MiB of text"), "{error}");
        }
        // One that fits no combination is there once.
        expand(&format!(
            "a: [{wide}]\ninclude:\n  - a: x\n    note: {long}\n"
        ))
        .unwrap();
    }

    #[test]
    fn from_json_is_read_only_over_a_needed_jobs_output() {
        let spec = MatrixSpec::parse(&Value::String(
            "${{ fromJson( needs.setup.outputs.matrix ) }}".into(),
        ))
        .unwrap();
        assert_eq!(
            spec,
            MatrixSpec::Whole(NeedsOutput {
                job: "setup".into(),
                output: "matrix".into()
            })
        );
        for refused in [
            "${{ fromJSON(secrets.MATRIX) }}",
            "${{ fromJSON(needs.setup.outputs.matrix || '{}') }}",
            "${{ needs.setup.outputs.matrix }}",
            "prefix ${{ fromJSON(needs.setup.outputs.matrix) }}",
            "${{ toJSON(needs.setup.outputs.matrix) }}",
        ] {
            assert!(
                MatrixSpec::parse(&Value::String(refused.into())).is_err(),
                "{refused}"
            );
        }
        let entries: Value = rg_core::yaml::from_str(
            "os: ${{ fromJSON(needs.setup.outputs.os) }}\ninclude:\n  - os: linux\n    big: true\n",
        )
        .unwrap();
        let spec = MatrixSpec::parse(&entries).unwrap();
        assert_eq!(
            spec.needs_outputs(),
            [&NeedsOutput {
                job: "setup".into(),
                output: "os".into()
            }]
        );
        let resolved = spec
            .resolve(|_| Some(r#"["linux", "mac"]"#.into()))
            .unwrap();
        assert_eq!(
            as_text(combinations(&resolved, &Budget::default()).unwrap()),
            [
                pairs(&[("os", "linux"), ("big", "true")]),
                pairs(&[("os", "mac")]),
            ]
        );
    }

    /// The last dimension written changes fastest, wherever the matrix is written.
    #[test]
    fn variants_are_in_the_order_the_matrix_is_written_in() {
        let json = r#"{"os": ["windows", "linux"], "arch": ["x64", "arm"]}"#;
        let expected = [
            pairs(&[("arch", "x64"), ("os", "windows")]),
            pairs(&[("arch", "arm"), ("os", "windows")]),
            pairs(&[("arch", "x64"), ("os", "linux")]),
            pairs(&[("arch", "arm"), ("os", "linux")]),
        ];
        let whole = |text: &str| MatrixSpec::parse(&Value::String(text.into())).unwrap();
        let mut of_the_run = whole("${{ fromJSON(inputs.m) }}");
        for expression in of_the_run.expressions_mut() {
            expression.reading = format!("fromJSON('{json}')");
            expression.settle(&Default::default(), &Budget::default());
        }
        let stored = serde_json::to_string(&of_the_run).unwrap();
        let written: Written = rg_core::yaml::from_str(json).unwrap();
        for (from, spec) in [
            ("the file", written.spec().unwrap()),
            ("a needed job", whole("${{ fromJSON(needs.a.outputs.m) }}")),
            ("the run", of_the_run),
            ("the database", serde_json::from_str(&stored).unwrap()),
        ] {
            let matrix = spec.resolve(|_| Some(json.into())).unwrap();
            let made = combinations(&matrix, &Budget::default()).unwrap();
            assert_eq!(as_text(made), expected, "{from}");
        }
    }

    #[test]
    fn what_the_run_gives_is_checked_like_the_file() {
        let settled = |written: &str, reading: &str| {
            let mut spec = MatrixSpec::parse(&Value::String(written.into())).unwrap();
            for expression in spec.expressions_mut() {
                expression.reading = reading.into();
                expression.settle(&Default::default(), &Budget::default());
            }
            spec.resolve(|_| None)
        };
        let resolved = settled(
            "${{ fromJSON(inputs.matrix) }}",
            r#"fromJSON('{"node": [18, 20.5], "lts": [true]}')"#,
        )
        .unwrap();
        assert_eq!(
            as_text(combinations(&resolved, &Budget::default()).unwrap()),
            [
                pairs(&[("lts", "true"), ("node", "18")]),
                pairs(&[("lts", "true"), ("node", "20.5")]),
            ]
        );
        for (reading, named) in [
            (
                "fromJSON('')",
                "`fromJSON(inputs.matrix)`: fromJSON() was given an empty text",
            ),
            ("fromJSON('{nope')", "is not JSON"),
            (
                "fromJSON('[1]')",
                "must be a JSON object of matrix dimensions",
            ),
            (
                r#"fromJSON('{"os": "linux"}')"#,
                "os must be a list of strings",
            ),
        ] {
            let error = settled("${{ fromJSON(inputs.matrix) }}", reading).expect_err(reading);
            assert!(error.contains(named), "{reading}: {error}");
        }
    }

    #[test]
    fn what_a_needed_job_left_is_checked_like_the_file() {
        let whole = MatrixSpec::Whole(NeedsOutput {
            job: "setup".into(),
            output: "matrix".into(),
        });
        for (output, named) in [
            ("", "`needs.setup.outputs.matrix` is empty"),
            ("{nope", "`needs.setup.outputs.matrix` is not JSON"),
            ("[1, 2]", "must be a JSON object of matrix dimensions"),
            (r#"{"os": "linux"}"#, "os must be a list of strings"),
            (
                r#"{"os": [{"a": 1}]}"#,
                "os[0] must be a string, number, or boolean",
            ),
            (r#"{"include": [1]}"#, "include[0] must be a mapping"),
        ] {
            let error = whole
                .resolve(|_| Some(output.to_string()))
                .expect_err(output);
            assert!(error.contains(named), "{output}: {error}");
        }
    }
}
