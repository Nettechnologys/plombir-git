//! The image a job without an `image:` gets for a label of its `runs-on:`
//! (`label_images`), on the server's own runner and on an external one.
//!
//! Nearly every Actions workflow says `runs-on: ubuntu-latest` and names no
//! container. The operator says once what such a label means on this machine, and
//! the job runs in a container like one that names the image itself.

use std::collections::BTreeMap;

/// The labels an external runner has an image for, with its polls: a JSON list in
/// ASCII. A server that does not know the header keeps such jobs from a runner
/// that runs jobs only in containers.
pub const IMAGE_LABELS_HEADER: &str = "x-plombir-git-runner-image-labels";

/// What the operator wrote. Labels are compared without regard to case, as they
/// are when a job is matched to a runner.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LabelImages(BTreeMap<String, LabelImage>);

/// A label as the operator wrote it, and its image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelImage {
    pub label: String,
    pub image: String,
}

impl LabelImages {
    /// Read `table`, which the settings file has under `key`. What no job could
    /// use stops the start by name.
    pub fn read(key: &str, table: &BTreeMap<String, String>) -> Result<Self, String> {
        let mut read = BTreeMap::<String, LabelImage>::new();
        for (label, image) in table {
            let refuse = |why: &str| Err(format!("{key}.{label:?} = {image:?}: {why}"));
            if label.trim().is_empty() || label.trim() != label {
                return refuse("a label is not empty and has no space around it");
            }
            if label.chars().any(char::is_control) {
                return refuse("a label has no control characters");
            }
            if let Err(why) = crate::image_reference::validate_image_reference(image) {
                return refuse(&why);
            }
            let entry = LabelImage {
                label: label.clone(),
                image: image.clone(),
            };
            if let Some(other) = read.insert(label.to_lowercase(), entry) {
                return refuse(&format!(
                    "{:?} is the same label, for case does not count; leave one of them",
                    other.label
                ));
            }
        }
        Ok(Self(read))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The image of a job that asks for `labels` and names none itself: that of the
    /// first of them that has one.
    pub fn of(&self, labels: &[String]) -> Option<&LabelImage> {
        labels
            .iter()
            .find_map(|label| self.0.get(&label.to_lowercase()))
    }

    /// The labels as [`IMAGE_LABELS_HEADER`] carries them.
    pub fn header(&self) -> String {
        let labels: Vec<&str> = self.0.values().map(|entry| entry.label.as_str()).collect();
        let mut text = String::new();
        for character in serde_json::json!(labels).to_string().chars() {
            if character.is_ascii() {
                text.push(character);
            } else {
                for unit in character.encode_utf16(&mut [0; 2]) {
                    text.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
        text
    }
}

impl LabelImage {
    /// What the log of the job says, `key` being where the operator wrote it.
    pub fn said(&self, key: &str) -> String {
        format!(
            "This job names no image and runs in `{}`, the image of its label `{}` ({key}).",
            self.image, self.label
        )
    }
}

/// The labels [`IMAGE_LABELS_HEADER`] names; none for what is not such a list.
pub fn parse_image_labels(header: &[u8]) -> Vec<String> {
    serde_json::from_slice(header).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        let entries = entries.iter();
        entries
            .map(|(label, image)| (label.to_string(), image.to_string()))
            .collect()
    }

    fn labels(labels: &[&str]) -> Vec<String> {
        labels.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn the_first_label_of_the_job_with_an_image_decides() {
        let images = LabelImages::read(
            "label_images",
            &table(&[("ubuntu-latest", "node:22-bookworm"), ("GPU", "cuda:12")]),
        )
        .unwrap();
        let image = |asked: &[&str]| {
            let found = images.of(&labels(asked));
            found.map(|found| (found.label.as_str(), found.image.as_str()))
        };
        let ubuntu = Some(("ubuntu-latest", "node:22-bookworm"));
        assert_eq!(image(&["Ubuntu-Latest"]), ubuntu);
        assert_eq!(
            image(&["self-hosted", "gpu", "ubuntu-latest"]),
            Some(("GPU", "cuda:12"))
        );
        assert_eq!(image(&["ubuntu-latest", "gpu"]), ubuntu);
        assert_eq!(image(&["ubuntu-22.04"]), None);
        assert_eq!(image(&[]), None);
    }

    #[test]
    fn what_no_job_could_use_is_refused_by_name() {
        for (entries, named) in [
            (
                &[("ubuntu-latest", "")][..],
                "ci.label_images.\"ubuntu-latest\" = \"\": image",
            ),
            (
                &[("ubuntu-latest", "--privileged")],
                "is not an image reference",
            ),
            (
                &[("ubuntu-latest", "node:22 ")],
                "is not an image reference",
            ),
            (&[("", "node:22")], "a label is not empty"),
            (&[(" gpu", "node:22")], "no space around it"),
            (&[("g\npu", "node:22")], "no control characters"),
            (
                &[("Ubuntu", "node:22"), ("ubuntu", "node:22")],
                "\"Ubuntu\" is the same label",
            ),
        ] {
            let error = LabelImages::read("ci.label_images", &table(entries)).unwrap_err();
            assert!(error.contains(named), "{entries:?}: {error}");
            assert!(error.starts_with("ci.label_images."), "{error}");
        }
        assert!(LabelImages::read("label_images", &table(&[]))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_server_reads_the_labels_that_a_runner_sends() {
        let written = ["ubuntu-latest", "a, \"b\"", "сборка", "🚀"];
        let entries = written.map(|label| (label, "node:22"));
        let images = LabelImages::read("label_images", &table(&entries)).unwrap();
        let header = images.header();
        assert!(
            header.bytes().all(|byte| (0x20..0x7f).contains(&byte)),
            "{header}"
        );
        let mut read = parse_image_labels(header.as_bytes());
        read.sort();
        let mut written = labels(&written);
        written.sort();
        assert_eq!(read, written);
        assert!(parse_image_labels(b"true").is_empty());
    }
}
