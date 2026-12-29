//! Retained fixtures catch accidental changes to stored rows and wire formats.
//! See docs/adr/0055-what-may-grow.md. This crate also writes and checks generated files.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

#[cfg(feature = "clap")]
pub mod commands;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    /// What it is, and which case of it.
    pub title: String,
    /// For what says so itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<u16>,
    pub value: Value,
}

impl Sample {
    pub fn new(title: impl Into<String>, value: Value) -> Self {
        Self {
            title: title.into(),
            schema: None,
            value,
        }
    }

    /// The first word of the title.
    pub fn kind(&self) -> &str {
        self.title.split(' ').next().unwrap_or_default()
    }
}

/// Reads a value of any version as a `T`, and writes it again.
pub fn again<T: Serialize + DeserializeOwned>(sample: &Sample) -> Result<Value, String> {
    let read: T = serde_json::from_str(&text(&sample.value)).map_err(|error| error.to_string())?;
    serde_json::to_value(read).map_err(|error| error.to_string())
}

/// A message as roost writes it, with its tag `t` first. Only then does serde read what follows as
/// JSON, where the keys of a map may be numbers.
fn text(value: &Value) -> String {
    match value {
        Value::Object(fields) => {
            let (tag, rest): (Vec<_>, Vec<_>) = fields.iter().partition(|(name, _)| *name == "t");
            let fields = tag.into_iter().chain(rest);
            let fields = fields.map(|(name, value)| format!("{}:{}", json!(name), text(value)));
            format!("{{{}}}", fields.collect::<Vec<_>>().join(","))
        }
        Value::Array(values) => {
            let values: Vec<_> = values.iter().map(text).collect();
            format!("[{}]", values.join(","))
        }
        value => value.to_string(),
    }
}

/// Writes a generated file, but not one that already says the same. Cargo goes by the time of the
/// last change and would compile again whatever includes the file.
pub fn write(path: &Path, text: &str) -> io::Result<()> {
    if fs::read_to_string(path).is_ok_and(|current| current == text) {
        return Ok(());
    }
    fs::write(path, text)
}

/// Checks a file that a test generates. `just schema` has the test write it first.
///
/// # Panics
/// If there is no such file, or it says something else.
pub fn check_generated(path: impl AsRef<Path>, expected: &str) {
    let path = path.as_ref();
    let show = path.display();
    if std::env::var("ROOST_UPDATE_MATRIX").is_ok_and(|update| update == "1") {
        write(path, expected).unwrap_or_else(|error| panic!("{show}: {error}"));
    }
    assert!(
        fs::read_to_string(path).ok().as_deref() == Some(expected),
        "{show}: run `just schema`"
    );
}

/// The files of one name in the calling crate.
#[macro_export]
macro_rules! forms {
    ($name:expr) => {
        $crate::Forms::new(
            env!("CARGO_MANIFEST_DIR"),
            env!("CARGO_PKG_VERSION"),
            $name,
            std::env::var("INSTA_UPDATE").is_ok_and(|update| update == "always"),
        )
    };
}

/// Checks every kind of row that the calling crate stores. Each needs a sample.
#[macro_export]
macro_rules! check_rows {
    ($($row:ty),+ $(,)?) => {
        $crate::Files::new($crate::forms!("rows"))
            $(.with(
                <$row as ::roost_store::Record>::KIND,
                Some(<$row as ::roost_store::Record>::SCHEMA),
                |sample| {
                    let schema = sample.schema.unwrap_or_default();
                    let row = ::roost_store::read_row::<$row>(schema, sample.value.clone());
                    ::serde_json::to_value(row.map_err(|error| error.to_string())?)
                        .map_err(|error| error.to_string())
                },
            ).row_schema(<$row as ::roost_store::Record>::KIND, |sample| {
                let schema = sample.schema.unwrap_or_default();
                let row = ::roost_store::read_row::<$row>(schema, sample.value.clone()).ok()?;
                Some(<$row as ::roost_store::Record>::write_schema(&row))
            }))+
            .check()
    };
}

pub struct Forms {
    directory: PathBuf,
    name: String,
    version: String,
    /// Whether to write the file of this version again.
    bless: bool,
}

impl Forms {
    pub fn new(manifest_directory: &str, version: &str, name: &str, bless: bool) -> Self {
        Self {
            directory: Path::new(manifest_directory).join("tests/forms"),
            name: name.to_owned(),
            version: version.to_owned(),
            bless,
        }
    }

    /// Checks samples that the caller makes: this version writes them as its file says, and `again`
    /// reads each that an earlier version wrote, and writes what it understood.
    ///
    /// # Panics
    /// If it does not.
    pub fn check(&self, samples: &[Sample], again: impl Fn(&Sample) -> Result<Value, String>) {
        self.check_own(samples);
        for sample in samples {
            self.check_one(&self.version, sample, &again);
        }
        self.check_earlier(again);
    }

    fn check_one(
        &self,
        version: &str,
        sample: &Sample,
        again: impl Fn(&Sample) -> Result<Value, String>,
    ) {
        let (name, title) = (&self.name, &sample.title);
        let read = again(sample).unwrap_or_else(|error| {
            panic!("this version cannot read `{title}` in {name} of {version}: {error}")
        });
        if let Some(lost) = lost(&sample.value, &read, String::new()) {
            panic!("this version loses {lost} of `{title}` in {name} of {version}");
        }
    }

    fn check_earlier(&self, again: impl Fn(&Sample) -> Result<Value, String>) {
        for version in self.versions() {
            if version != self.version {
                for sample in self.read(&version) {
                    self.check_one(&version, &sample, &again);
                }
            }
        }
    }

    fn check_own(&self, samples: &[Sample]) {
        let path = self.path(&self.version);
        if self.bless {
            let mut text = serde_json::to_string_pretty(samples).unwrap_or_default();
            text.push('\n');
            fs::create_dir_all(&self.directory).unwrap_or_else(|error| panic!("{error}"));
            write(&path, &text).unwrap_or_else(|error| panic!("{error}"));
            return;
        }
        let known = if path.exists() {
            self.read(&self.version)
        } else {
            Vec::new()
        };
        for sample in samples {
            assert!(
                known.contains(sample),
                "{} does not say how this version writes `{}`; if it may change as \
                 docs/adr/0055-what-may-grow.md says, `just bless` adds that",
                path.display(),
                sample.title
            );
        }
        assert_eq!(known.len(), samples.len(), "{}", path.display());
    }

    fn path(&self, version: &str) -> PathBuf {
        let file = format!("{}-{version}.json", self.name);
        self.directory.join(file)
    }

    fn read(&self, version: &str) -> Vec<Sample> {
        let path = self.path(version);
        let text = fs::read_to_string(&path);
        let text = text.unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }

    /// In their order.
    fn versions(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(&self.directory) else {
            return Vec::new();
        };
        let mut versions: Vec<_> = entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter_map(|file| {
                let version = file.strip_prefix(&self.name)?.strip_prefix('-')?;
                let version = version.strip_suffix(".json")?;
                let is_version = version.starts_with(|c: char| c.is_ascii_digit());
                is_version.then(|| version.to_owned())
            })
            .collect();
        versions.sort_by_key(|version| order(version));
        versions
    }
}

fn order(version: &str) -> Vec<u64> {
    let numbers = version.split(|c: char| !c.is_ascii_digit());
    numbers.filter_map(|number| number.parse().ok()).collect()
}

/// Reads a sample, and writes it in the form of today.
type Again = fn(&Sample) -> Result<Value, String>;

/// Samples that are nowhere but in the files, because no test makes them all. This version still
/// writes its own file: it reads each sample and writes it again.
pub struct Files {
    forms: Forms,
    kinds: BTreeMap<String, (Option<u16>, Again)>,
    schemas: BTreeMap<&'static str, fn(&Sample) -> Option<u16>>,
}

impl Files {
    pub fn new(forms: Forms) -> Self {
        Self {
            forms,
            kinds: BTreeMap::new(),
            schemas: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn row_schema(mut self, kind: &'static str, select: fn(&Sample) -> Option<u16>) -> Self {
        self.schemas.insert(kind, select);
        self
    }

    #[must_use]
    pub fn with(mut self, kind: impl Into<String>, schema: Option<u16>, again: Again) -> Self {
        self.kinds.insert(kind.into(), (schema, again));
        self
    }

    /// # Panics
    /// If this version does not read a sample of an earlier one, or loses a part of it.
    pub fn check(self) {
        let versions = self.forms.versions();
        // A new version starts with what the last one wrote.
        let own = versions
            .iter()
            .rfind(|version| order(version) <= order(&self.forms.version));
        let own = own.map(|version| self.forms.read(version));
        let own: Vec<_> = (own.unwrap_or_default().into_iter())
            .map(|sample| self.today(sample))
            .collect();
        self.forms.check_own(&own);
        for kind in self.kinds.keys() {
            assert!(
                own.iter().any(|sample| sample.kind() == *kind),
                "there is no sample of `{kind}` in {}",
                self.forms.path(&self.forms.version).display()
            );
        }
        for version in versions {
            for sample in self.forms.read(&version) {
                let (schema, again) = self.kind(&sample);
                if sample.schema == schema {
                    self.forms.check_one(&version, &sample, again);
                } else if let Err(error) = again(&sample) {
                    panic!(
                        "this version cannot upgrade `{}` of {version}: {error}",
                        sample.title
                    );
                }
            }
        }
    }

    fn kind(&self, sample: &Sample) -> (Option<u16>, Again) {
        let kind = self.kinds.get(sample.kind());
        let &(schema, again) = kind.unwrap_or_else(|| panic!("nobody reads a `{}`", sample.kind()));
        let selected = self
            .schemas
            .get(sample.kind())
            .and_then(|pick| pick(sample));
        (selected.or(schema), again)
    }

    /// The sample as this version writes it.
    fn today(&self, mut sample: Sample) -> Sample {
        let (schema, again) = self.kind(&sample);
        let read = again(&sample).or_else(|_| {
            // Until this version is out, nobody has rows of its earlier schemas.
            sample.schema = schema;
            again(&sample)
        });
        let value = read.unwrap_or_else(|error| {
            panic!(
                "this version cannot read `{}`: {error}; until it is out, change the sample in {}, \
                 or take it away if nothing can have written it",
                sample.title,
                self.forms.path(&self.forms.version).display()
            )
        });
        Sample {
            schema,
            value,
            ..sample
        }
    }
}

/// The first part of `old` that is not the same in `new`.
fn lost(old: &Value, new: &Value, at: String) -> Option<String> {
    match (old, new) {
        (Value::Object(old), Value::Object(new)) => old.iter().find_map(|(name, old)| {
            let at = format!("{at}.{name}");
            match new.get(name) {
                Some(new) => lost(old, new, at),
                None => Some(at),
            }
        }),
        (Value::Array(old), Value::Array(new)) if old.len() == new.len() => {
            let pairs = old.iter().zip(new).enumerate();
            pairs
                .into_iter()
                .find_map(|(index, (old, new))| lost(old, new, format!("{at}[{index}]")))
        }
        _ => (old != new).then_some(at),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        panic::{AssertUnwindSafe, catch_unwind},
        time::{Duration, SystemTime},
    };

    use tempfile::TempDir;

    use super::*;

    fn forms(directory: &TempDir, version: &str, bless: bool) -> Forms {
        Forms::new(directory.path().to_str().unwrap(), version, "pets", bless)
    }

    fn says(test: impl FnOnce()) -> String {
        let error = catch_unwind(AssertUnwindSafe(test)).unwrap_err();
        *error.downcast::<String>().unwrap()
    }

    fn same(sample: &Sample) -> Result<Value, String> {
        Ok(sample.value.clone())
    }

    #[test]
    fn a_file_that_says_the_same_keeps_the_time_of_its_change() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("schema.json");
        write(&file, "{}").unwrap();
        let long_ago = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        let open = fs::File::options().write(true).open(&file).unwrap();
        open.set_modified(long_ago).unwrap();
        let changed = || fs::metadata(&file).unwrap().modified().unwrap();
        write(&file, "{}").unwrap();
        assert_eq!(changed(), long_ago);
        write(&file, "[]").unwrap();
        assert_ne!(changed(), long_ago);
    }

    #[test]
    fn whatever_is_wrong_with_a_generated_file_the_error_says_how_to_write_it() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("schema.json");
        let error = || says(|| check_generated(&file, "{}"));
        assert!(error().contains("run `just schema`"));
        for wrong in [&b"[]"[..], b"\xff"] {
            fs::write(&file, wrong).unwrap();
            assert!(error().contains("run `just schema`"));
        }
        fs::write(&file, "{}").unwrap();
        check_generated(&file, "{}");
    }

    #[test]
    fn what_is_written_has_to_be_in_the_file_of_this_version() {
        let directory = tempfile::tempdir().unwrap();
        let cat = [Sample::new("cat", json!({ "legs": 4 }))];
        let missing = says(|| forms(&directory, "0.1.0", false).check(&cat, same));
        assert!(missing.contains("just bless"), "{missing}");
        forms(&directory, "0.1.0", true).check(&cat, same);
        forms(&directory, "0.1.0", false).check(&cat, same);
        let bird = [Sample::new("cat", json!({ "legs": 2 }))];
        says(|| forms(&directory, "0.1.0", false).check(&bird, same));
    }

    #[test]
    fn a_later_version_may_only_add() {
        let directory = tempfile::tempdir().unwrap();
        let cat = [Sample::new("cat", json!({ "legs": 4, "names": ["Tom"] }))];
        forms(&directory, "0.9.0", true).check(&cat, same);

        let later = forms(&directory, "0.10.0", true);
        later.check(&[], |sample| {
            let mut value = sample.value.clone();
            value["tail"] = json!(true);
            Ok(value)
        });
        let less = says(|| later.check(&[], |_| Ok(json!({ "legs": 4, "names": [] }))));
        assert!(
            less.contains("loses .names of `cat` in pets of 0.9.0"),
            "{less}"
        );
        let nothing = says(|| later.check(&[], |_| Err("what is a cat?".to_owned())));
        assert!(nothing.contains("what is a cat?"), "{nothing}");
        // The file of an earlier version stays as it is.
        assert_eq!(forms(&directory, "0.9.0", false).read("0.9.0"), cat);
    }

    fn cat(sample: &Sample) -> Result<Value, String> {
        let legs = match sample.schema {
            Some(2) => sample.value["legs"].as_u64(),
            Some(1) => sample.value["paws"].as_u64(),
            _ => None,
        };
        Ok(json!({ "legs": legs.ok_or("it cannot walk")? }))
    }

    #[test]
    fn rows_of_an_earlier_schema_are_upgraded() {
        let directory = tempfile::tempdir().unwrap();
        let write = |version: &str, schema: u16, value: Value| {
            let sample = Sample {
                schema: Some(schema),
                ..Sample::new("cat", value)
            };
            forms(&directory, version, true).check_own(&[sample]);
        };
        let rows = |bless| {
            let forms = forms(&directory, "0.2.0", bless);
            Files::new(forms).with("cat", Some(2), cat).check();
        };
        write("0.1.0", 1, json!({ "paws": 4 }));
        assert!(says(|| rows(false)).contains("just bless"));
        rows(true);
        rows(false);
        let own = forms(&directory, "0.2.0", false).read("0.2.0");
        assert_eq!(
            (own[0].schema, &own[0].value),
            (Some(2), &json!({ "legs": 4 }))
        );

        write("0.1.0", 1, json!({ "claws": 4 }));
        let refused = says(|| rows(false));
        assert!(
            refused.contains("cannot upgrade `cat` of 0.1.0"),
            "{refused}"
        );
        write("0.1.0", 2, json!({ "legs": 4, "name": "Tom" }));
        assert!(says(|| rows(false)).contains("loses .name"));
    }

    /// Or nobody would notice that there are fewer.
    #[test]
    fn a_sample_that_cannot_be_read_any_more_stays_in_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let blind = [Sample {
            schema: Some(2),
            ..Sample::new("cat", json!({ "eyes": 0 }))
        }];
        forms(&directory, "0.1.0", true).check_own(&blind);
        let rows = Files::new(forms(&directory, "0.1.0", true)).with("cat", Some(2), cat);
        let refused = says(|| rows.check());
        assert!(refused.contains("cannot read `cat`"), "{refused}");
        assert_eq!(forms(&directory, "0.1.0", false).read("0.1.0"), blind);
    }

    #[test]
    fn every_kind_needs_a_sample() {
        let directory = tempfile::tempdir().unwrap();
        let rows = Files::new(forms(&directory, "0.1.0", true)).with("cat", Some(2), cat);
        assert!(says(|| rows.check()).contains("no sample of `cat`"));
    }
}
