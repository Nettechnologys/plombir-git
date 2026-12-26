//! The documents RubyGems serves in Ruby's own serialization, `Marshal` 4.8.
//!
//! The compact index says which gems there are, but `gem install` resolves with
//! the full specification of the gem it was asked for, and it knows one place
//! for that: `quick/Marshal.4.8/{name}-{version}.gemspec.rz`. The lists behind
//! `gem search`, `gem outdated` and `gem fetch` have the same form.
//!
//! Written from the fields `Gem::Specification#_dump` puts down, in its order.
//! Only what `Gem::SafeMarshal` lets a client load appears here.

use std::cmp::Ordering;
use std::io::Write as _;

use super::adapters::rubygems::RubyGemsDep;

/// What a client needs to know about a gem before it has the file.
pub struct GemSpecification<'a> {
    pub name: &'a str,
    pub version: &'a str,
    /// `ruby` for a gem with no native code.
    pub platform: &'a str,
    /// `yyyy-mm-dd`
    pub date: &'a str,
    pub summary: &'a str,
    pub description: Option<&'a str>,
    pub homepage: Option<&'a str>,
    pub license: Option<&'a str>,
    pub ruby_version: Option<&'a str>,
    pub rubygems_version: Option<&'a str>,
    pub dependencies: &'a [RubyGemsDep],
}

/// One line of a list of gems.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GemListEntry {
    pub name: String,
    pub version: String,
    pub platform: String,
}

/// Which gems a list has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GemList {
    /// `specs.4.8.gz`: every release.
    Released,
    /// `latest_specs.4.8.gz`: the newest release for each platform.
    Latest,
    /// `prerelease_specs.4.8.gz`
    Prerelease,
}

/// `quick/Marshal.4.8/….gemspec.rz`
pub fn build_quick_gemspec(spec: &GemSpecification<'_>) -> std::io::Result<Vec<u8>> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&specification(spec))?;
    encoder.finish()
}

/// `specs.4.8.gz` and its two siblings, out of every gem of a registry.
pub fn build_gem_list(gems: Vec<GemListEntry>, list: GemList) -> std::io::Result<Vec<u8>> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&name_tuples(&select(gems, list)))?;
    encoder.finish()
}

fn select(mut gems: Vec<GemListEntry>, list: GemList) -> Vec<GemListEntry> {
    gems.retain(|gem| is_prerelease(&gem.version) == (list == GemList::Prerelease));
    gems.sort_by(|a, b| {
        (&a.name, &a.platform)
            .cmp(&(&b.name, &b.platform))
            .then_with(|| compare_versions(&b.version, &a.version))
    });
    if list == GemList::Latest {
        gems.dedup_by(|a, b| a.name == b.name && a.platform == b.platform);
    }
    gems
}

/// `Gem::Version#prerelease?`: a letter anywhere, or the dash that stands for
/// `.pre.`.
fn is_prerelease(version: &str) -> bool {
    version.contains(|character: char| character.is_ascii_alphabetic() || character == '-')
}

/// `Gem::Version#<=>`: numbers by value, words by letters, a word before a
/// number, and a missing part counts as zero.
fn compare_versions(a: &str, b: &str) -> Ordering {
    let (a, b) = (segments(a), segments(b));
    for index in 0..a.len().max(b.len()) {
        let zero = Segment::Number(String::new());
        let ordering = a
            .get(index)
            .unwrap_or(&zero)
            .cmp(b.get(index).unwrap_or(&zero));
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

#[derive(PartialEq, Eq)]
enum Segment {
    Word(String),
    /// Without leading zeros, so the longer one is the larger one.
    Number(String),
}

impl Ord for Segment {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Word(a), Self::Word(b)) => a.cmp(b),
            (Self::Number(a), Self::Number(b)) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
            (Self::Word(_), Self::Number(_)) => Ordering::Less,
            (Self::Number(_), Self::Word(_)) => Ordering::Greater,
        }
    }
}

impl PartialOrd for Segment {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn segments(version: &str) -> Vec<Segment> {
    let version = version.replace('-', ".pre.");
    let mut segments = Vec::new();
    let mut rest = version.as_str();
    while let Some(first) = rest.chars().next() {
        let of_the_same_kind = |character: char| {
            if first.is_ascii_digit() {
                character.is_ascii_digit()
            } else {
                character.is_ascii_alphabetic()
            }
        };
        let end = rest
            .find(|character: char| !of_the_same_kind(character))
            .unwrap_or(rest.len());
        if end == 0 {
            rest = &rest[first.len_utf8()..];
            continue;
        }
        segments.push(if first.is_ascii_digit() {
            Segment::Number(rest[..end].trim_start_matches('0').to_owned())
        } else {
            Segment::Word(rest[..end].to_owned())
        });
        rest = &rest[end..];
    }
    segments
}

fn name_tuples(gems: &[GemListEntry]) -> Vec<u8> {
    let mut out = Marshal::new();
    out.array(gems.len());
    for gem in gems {
        out.array(3);
        out.string(&gem.name);
        out.version(&gem.version);
        out.string(&gem.platform);
    }
    out.bytes
}

fn specification(spec: &GemSpecification<'_>) -> Vec<u8> {
    let mut fields = Marshal::new();
    fields.array(19);
    // The version of RubyGems that built the gem. The registry does not keep
    // it, and the client does nothing with it.
    fields.string("3.0.0");
    fields.integer(4); // specification_version
    fields.string(spec.name);
    fields.version(spec.version);
    fields.string(spec.date);
    fields.string(spec.summary);
    fields.requirement(spec.ruby_version.unwrap_or_default());
    fields.requirement(spec.rubygems_version.unwrap_or_default());
    fields.string(spec.platform); // original_platform
    fields.array(spec.dependencies.len());
    for dependency in spec.dependencies {
        fields.dependency(dependency);
    }
    fields.string(""); // rubyforge_project
    fields.nil(); // email
    fields.array(0); // authors
    fields.optional_string(spec.description);
    fields.optional_string(spec.homepage);
    fields.bytes.push(b'T'); // has_rdoc
    fields.string(spec.platform); // new_platform
    match spec.license {
        Some(license) => {
            fields.array(1);
            fields.string(license);
        }
        None => fields.array(0),
    }
    fields.bytes.extend_from_slice(b"{\0"); // metadata

    let mut out = Marshal::new();
    out.bytes.push(b'u');
    out.symbol("Gem::Specification");
    out.raw(&fields.bytes);
    out.bytes
}

struct Marshal {
    bytes: Vec<u8>,
    /// A symbol is written once and referred to by its number after that.
    symbols: Vec<&'static str>,
}

impl Marshal {
    fn new() -> Self {
        Self {
            bytes: vec![4, 8],
            symbols: Vec::new(),
        }
    }

    /// A number the way the format counts lengths, references and fixnums.
    /// None here is negative or reaches 2³⁰.
    fn number(&mut self, number: usize) {
        match u8::try_from(number) {
            Ok(0) => self.bytes.push(0),
            Ok(small @ 1..=122) => self.bytes.push(small + 5),
            _ => {
                let little = number.to_le_bytes();
                let width = little.iter().rposition(|byte| *byte != 0).unwrap_or(0) + 1;
                self.bytes.push(width as u8);
                self.bytes.extend_from_slice(&little[..width]);
            }
        }
    }

    fn raw(&mut self, bytes: &[u8]) {
        self.number(bytes.len());
        self.bytes.extend_from_slice(bytes);
    }

    fn integer(&mut self, number: usize) {
        self.bytes.push(b'i');
        self.number(number);
    }

    fn nil(&mut self) {
        self.bytes.push(b'0');
    }

    fn array(&mut self, len: usize) {
        self.bytes.push(b'[');
        self.number(len);
    }

    fn symbol(&mut self, name: &'static str) {
        if let Some(index) = self.symbols.iter().position(|known| *known == name) {
            self.bytes.push(b';');
            self.number(index);
        } else {
            self.symbols.push(name);
            self.bytes.push(b':');
            self.raw(name.as_bytes());
        }
    }

    /// A string and the instance variable that says it is UTF-8.
    fn string(&mut self, text: &str) {
        self.bytes.extend_from_slice(b"I\"");
        self.raw(text.as_bytes());
        self.number(1);
        self.symbol("E");
        self.bytes.push(b'T');
    }

    fn optional_string(&mut self, text: Option<&str>) {
        match text {
            Some(text) => self.string(text),
            None => self.nil(),
        }
    }

    fn version(&mut self, version: &str) {
        self.bytes.push(b'U');
        self.symbol("Gem::Version");
        self.array(1);
        self.string(version);
    }

    /// `>= 2.0, < 4.0`, the spelling the gemspec facts are stored in.
    fn requirement(&mut self, constraints: &str) {
        let mut constraints: Vec<&str> = constraints
            .split(',')
            .map(str::trim)
            .filter(|constraint| !constraint.is_empty())
            .collect();
        if constraints.is_empty() {
            constraints.push(">= 0");
        }
        self.bytes.push(b'U');
        self.symbol("Gem::Requirement");
        self.array(1);
        self.array(constraints.len());
        for constraint in constraints {
            let version = constraint.trim_start_matches(['=', '!', '<', '>', '~']);
            let operator = &constraint[..constraint.len() - version.len()];
            self.array(2);
            self.string(if operator.is_empty() { "=" } else { operator });
            self.version(version.trim());
        }
    }

    fn dependency(&mut self, dependency: &RubyGemsDep) {
        self.bytes.push(b'o');
        self.symbol("Gem::Dependency");
        self.number(5);
        self.symbol("@name");
        self.string(&dependency.name);
        self.symbol("@requirement");
        self.requirement(&dependency.requirements);
        self.symbol("@type");
        self.symbol("runtime");
        self.symbol("@prerelease");
        self.bytes.push(b'F');
        self.symbol("@version_requirements");
        self.requirement(&dependency.requirements);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Loaded with `Marshal.load` by RubyGems 3.4.10 before it was written
    /// down: `full_name` is `matrix-live-gem-1.0.0-java`, the dependency is
    /// `matrix-live-dep (>= 1.0.1, ~> 1.0)`.
    #[test]
    fn a_specification_is_the_one_ruby_loaded() {
        let spec = specification(&GemSpecification {
            name: "matrix-live-gem",
            version: "1.0.0",
            platform: "java",
            date: "2026-12-26",
            summary: "Краткое описание",
            description: None,
            homepage: Some("https://example.com"),
            license: Some("MIT"),
            ruby_version: Some(">= 2.7, < 4"),
            rubygems_version: None,
            dependencies: &[RubyGemsDep {
                name: "matrix-live-dep".into(),
                requirements: ">= 1.0.1, ~> 1.0".into(),
            }],
        });
        assert_eq!(hex::encode(spec), "0408753a1747656d3a3a53706563696669636174696f6e021d0204085b1849220a332e302e30063a06455469094922146d61747269782d6c6976652d67656d063b0054553a1147656d3a3a56657273696f6e5b0649220a312e302e30063b005449220f323032362d31322d3236063b0054492224d09ad180d0b0d182d0bad0bed0b520d0bed0bfd0b8d181d0b0d0bdd0b8d0b5063b0054553a1547656d3a3a526571756972656d656e745b065b075b074922073e3d063b0054553b065b06492208322e37063b00545b074922063c063b0054553b065b0649220634063b0054553b075b065b065b074922073e3d063b0054553b065b0649220630063b00544922096a617661063b00545b066f3a1447656d3a3a446570656e64656e63790a3a0a406e616d654922146d61747269782d6c6976652d646570063b00543a1140726571756972656d656e74553b075b065b075b074922073e3d063b0054553b065b0649220a312e302e31063b00545b074922077e3e063b0054553b065b06492208312e30063b00543a0a40747970653a0c72756e74696d653a104070726572656c65617365463a1a4076657273696f6e5f726571756972656d656e7473553b075b065b075b074922073e3d063b0054553b065b0649220a312e302e31063b00545b074922077e3e063b0054553b065b06492208312e30063b0054492200063b0054305b003049221868747470733a2f2f6578616d706c652e636f6d063b0054544922096a617661063b00545b064922084d4954063b00547b00");
    }

    #[test]
    fn a_list_is_the_one_ruby_loaded() {
        let gem = |name: &str, version: &str, platform: &str| GemListEntry {
            name: name.into(),
            version: version.into(),
            platform: platform.into(),
        };
        let list = name_tuples(&[gem("a", "1.0", "ruby"), gem("b", "2.0", "java")]);
        assert_eq!(hex::encode(list), "04085b075b0849220661063a064554553a1147656d3a3a56657273696f6e5b06492208312e30063b005449220972756279063b00545b0849220662063b0054553b065b06492208322e30063b00544922096a617661063b0054");
    }

    #[test]
    fn long_strings_have_their_length_in_as_many_bytes_as_it_takes() {
        for (len, head) in [
            (0, vec![0]),
            (122, vec![127]),
            (123, vec![1, 123]),
            (255, vec![1, 255]),
            (256, vec![2, 0, 1]),
            (70_000, vec![3, 0x70, 0x11, 1]),
        ] {
            let mut out = Marshal::new();
            out.number(len);
            assert_eq!(out.bytes[2..], head, "{len}");
        }
    }

    #[test]
    fn the_newest_release_is_the_one_ruby_calls_the_newest() {
        for pair in [
            ["1.0.0.rc1", "1.0.0"],
            ["1.0-1", "1.0"],
            ["1.9.0", "1.10.0"],
            ["1.0.a", "1.0.b"],
            ["1.99999999999999999999998", "1.99999999999999999999999"],
        ] {
            assert_eq!(
                compare_versions(pair[0], pair[1]),
                Ordering::Less,
                "{pair:?}"
            );
        }
        assert_eq!(compare_versions("1.0", "1.0.0"), Ordering::Equal);

        let gem = |version: &str, platform: &str| GemListEntry {
            name: "a".into(),
            version: version.into(),
            platform: platform.into(),
        };
        let gems = vec![
            gem("1.10.0", "ruby"),
            gem("1.9.0", "ruby"),
            gem("1.0.0", "java"),
            gem("2.0.0.rc1", "ruby"),
        ];
        let chosen = |list| {
            select(gems.clone(), list)
                .into_iter()
                .map(|gem| format!("{}-{}", gem.version, gem.platform))
                .collect::<Vec<_>>()
        };
        assert_eq!(chosen(GemList::Latest), ["1.0.0-java", "1.10.0-ruby"]);
        assert_eq!(chosen(GemList::Prerelease), ["2.0.0.rc1-ruby"]);
        assert_eq!(chosen(GemList::Released).len(), 3);
    }
}
