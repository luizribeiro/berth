//! Fixtures catch accidental changes to stored rows and wire formats.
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

#[macro_export]
macro_rules! forms {
    ($name:expr) => {
        $crate::Forms::new(
            env!("CARGO_MANIFEST_DIR"),
            $name,
            std::env::var("INSTA_UPDATE").is_ok_and(|update| update == "always"),
        )
    };
}

/// Checks every kind of row that the calling crate stores. Each needs a sample.
#[macro_export]
macro_rules! check_rows {
    ($($row:ty),+ $(,)?) => {
        $crate::forms!("rows")
            $(.with(
                <$row as ::roost_store::Record>::KIND,
                Some(<$row as ::roost_store::Record>::SCHEMA),
                $crate::again::<$row>,
            ))+
            .check_file()
    };
}

pub struct Forms {
    path: PathBuf,
    bless: bool,
    kinds: BTreeMap<String, (Option<u16>, Reader)>,
}

type Reader = fn(&Sample) -> Result<Value, String>;

impl Forms {
    pub fn new(manifest_directory: &str, name: &str, bless: bool) -> Self {
        Self {
            path: Path::new(manifest_directory)
                .join("tests/forms")
                .join(format!("{name}.json")),
            bless,
            kinds: BTreeMap::new(),
        }
    }

    /// # Panics
    /// If a generated sample changes on a round trip or differs from its fixture.
    pub fn check(&self, samples: &[Sample], again: impl Fn(&Sample) -> Result<Value, String>) {
        for sample in samples {
            let value = self.round_trip(sample, &again);
            assert_eq!(
                sample.value,
                value,
                "{}: {}",
                self.path.display(),
                sample.title
            );
        }
        self.compare(samples, None);
    }

    #[must_use]
    pub fn with(mut self, kind: impl Into<String>, schema: Option<u16>, reader: Reader) -> Self {
        self.kinds.insert(kind.into(), (schema, reader));
        self
    }

    /// # Panics
    /// If a kind lacks an example or an example fails to round trip.
    pub fn check_file(self) {
        let path = self.path.display();
        let text = self.read("");
        let mut samples: Vec<Sample> =
            serde_json::from_str(&text).unwrap_or_else(|error| panic!("{path}: {error}"));
        for kind in self.kinds.keys() {
            assert!(
                samples.iter().any(|s| s.kind() == kind),
                "{path}: no sample of `{kind}`"
            );
        }
        for sample in &mut samples {
            let kind = sample.kind();
            let &(schema, reader) = self
                .kinds
                .get(kind)
                .unwrap_or_else(|| panic!("{path}: no reader for `{kind}`"));
            sample.schema = schema;
            sample.value = self.round_trip(sample, reader);
        }
        self.compare(&samples, Some(text));
    }

    fn round_trip(
        &self,
        sample: &Sample,
        reader: impl Fn(&Sample) -> Result<Value, String>,
    ) -> Value {
        reader(sample).unwrap_or_else(|error| {
            panic!(
                "{}: cannot read `{}`: {error}",
                self.path.display(),
                sample.title
            )
        })
    }

    fn read(&self, missing: &str) -> String {
        fs::read_to_string(&self.path).unwrap_or_else(|error| {
            let hint = if error.kind() == io::ErrorKind::NotFound {
                missing
            } else {
                ""
            };
            panic!("{}: {error}{hint}", self.path.display())
        })
    }

    fn compare(&self, samples: &[Sample], original: Option<String>) {
        let path = self.path.display();
        let mut text =
            serde_json::to_string_pretty(samples).unwrap_or_else(|error| panic!("{path}: {error}"));
        text.push('\n');
        if self.bless {
            fs::create_dir_all(self.path.parent().expect("fixture directory"))
                .and_then(|()| write(&self.path, &text))
                .unwrap_or_else(|error| panic!("{path}: {error}"));
        } else {
            let known = original.unwrap_or_else(|| self.read(" (generate it with `just bless`)"));
            if known != text {
                let line = 1 + known
                    .split_inclusive('\n')
                    .zip(text.split_inclusive('\n'))
                    .take_while(|(a, b)| a == b)
                    .count();
                panic!("{path}:{line}: review the format change and run `just bless`");
            }
        }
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

    fn forms(directory: &TempDir, bless: bool) -> Forms {
        Forms::new(directory.path().to_str().unwrap(), "pets", bless)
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
    fn generated_samples_must_match_and_round_trip_even_when_blessing() {
        let directory = tempfile::tempdir().unwrap();
        let cat = [Sample::new("cat", json!({ "legs": 4 }))];
        let manual = says(|| forms(&directory, true).check_file());
        assert!(
            manual.contains("pets.json") && !manual.contains("just bless"),
            "{manual}"
        );
        let missing = says(|| forms(&directory, false).check(&cat, same));
        assert!(missing.contains("just bless"), "{missing}");
        forms(&directory, true).check(&cat, same);
        forms(&directory, false).check(&cat, same);
        let bird = [Sample::new("cat", json!({ "legs": 2 }))];
        says(|| forms(&directory, false).check(&bird, same));
        says(|| forms(&directory, true).check(&bird, |_| Ok(json!({}))));
        forms(&directory, false).check(&cat, same);
    }

    #[test]
    fn a_mismatch_reports_the_first_changed_line() {
        let directory = tempfile::tempdir().unwrap();
        let mut pets = [Sample::new("cat", json!(4)), Sample::new("bird", json!(2))];
        forms(&directory, true).check(&pets, same);
        pets[1].value = json!(4);
        let error = says(|| forms(&directory, false).check(&pets, same));
        assert!(error.contains("pets.json:8:"), "{error}");
    }

    #[test]
    fn a_fixture_needs_a_sample_for_each_reader_and_a_reader_for_each_sample() {
        let directory = tempfile::tempdir().unwrap();
        forms(&directory, true).check(&[Sample::new("cat", json!(4))], same);
        let rows = || forms(&directory, true);
        let missing = says(|| rows().with("dog", None, same).check_file());
        assert!(missing.contains("no sample of `dog`"), "{missing}");
        let unknown = says(|| rows().check_file());
        assert!(unknown.contains("no reader for `cat`"), "{unknown}");
    }

    #[test]
    fn a_row_requires_the_declared_schema_and_bless_never_drops_unreadable_samples() {
        let directory = tempfile::tempdir().unwrap();
        let cat = [Sample::new("cat", json!(4))];
        forms(&directory, true).check(&cat, same);
        let rows = |bless| forms(&directory, bless).with("cat", Some(2), again::<u8>);
        assert!(says(|| rows(false).check_file()).contains("just bless"));
        rows(true).check_file();
        rows(false).check_file();
        let broken = forms(&directory, true).with("cat", Some(2), again::<String>);
        let error = says(|| broken.check_file());
        assert!(error.contains("cannot read `cat`"), "{error}");
        rows(false).check_file();
    }
}
