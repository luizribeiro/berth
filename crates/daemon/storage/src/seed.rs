//! The NoCloud data source of cloud-init: a volume labelled `cidata` with files for it, and maybe
//! with the guest agent.

use std::{collections::BTreeMap, path::Path};

use berth_api::{Problem, ProblemCode};
use berth_privd_proto::MAX_SEED;
use berth_spec::CloudInitSpec;
use berth_types::{GuestMetadata, Name};
use serde::Serialize;

use crate::iso;

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct MetaData<'a> {
    /// cloud-init sets a guest up again when this changes.
    instance_id: String,
    local_hostname: &'a str,
}

#[derive(Serialize)]
struct UserData<'a> {
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    users: &'a [User<'a>],
    /// For the user that the image brings along.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    ssh_authorized_keys: &'a [String],
}

#[derive(Serialize)]
struct User<'a> {
    name: &'a str,
    shell: &'a str,
    sudo: &'a str,
    lock_passwd: bool,
    hashed_passwd: &'a str,
    ssh_authorized_keys: &'a [String],
}

/// JSON is YAML, except that YAML wants more characters escaped.
fn yaml(value: &impl Serialize) -> Result<String, Problem> {
    let json = serde_json::to_string(value)
        .map_err(|error| Problem::new(ProblemCode::Internal, error.to_string()))?;
    let unprintable = |c| {
        matches!(
            c,
            '\u{7f}'..='\u{9f}' | '\u{feff}' | '\u{fffe}' | '\u{ffff}'
        )
    };
    let mut text = String::with_capacity(json.len());
    // Outside of strings JSON is plain ASCII, so these can only be inside of one.
    for c in json.chars() {
        if unprintable(c) {
            text.push_str(&format!("\\u{:04x}", u32::from(c)));
        } else {
            text.push(c);
        }
    }
    Ok(text)
}

/// Files by their names.
pub type Files = BTreeMap<String, Vec<u8>>;

/// What installs the guest agent: `vendor-data`, which cloud-init runs, and the files that it needs.
pub async fn agent_files(directory: &Path) -> Result<Files, Problem> {
    let read = async {
        let mut files = Files::new();
        let mut entries = tokio::fs::read_dir(directory).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            files.insert(name, tokio::fs::read(entry.path()).await?);
        }
        Ok::<_, std::io::Error>(files)
    };
    read.await.map_err(|error| {
        let detail = format!("the guest agent in {}: {error}", directory.display());
        Problem::new(ProblemCode::Internal, detail)
    })
}

/// `files` go onto the volume besides.
pub fn build(
    metadata: &GuestMetadata,
    spec: &CloudInitSpec,
    mut files: Files,
) -> Result<Vec<u8>, Problem> {
    let hostname = [&spec.hostname, &metadata.hostname]
        .into_iter()
        .find_map(Option::as_deref);
    let meta_data = yaml(&MetaData {
        instance_id: metadata.vm.to_string(),
        local_hostname: hostname.unwrap_or(metadata.name.as_str()),
    })?;
    let user_data = match &spec.user_data {
        Some(user_data) => user_data.clone(),
        None => cloud_config(metadata, spec)?,
    };
    files.insert("meta-data".into(), meta_data.into());
    files.insert("user-data".into(), user_data.into());
    let files: Vec<_> = (files.iter())
        .map(|(name, content)| (name.as_str(), content.as_slice()))
        .collect();
    let image = iso::image("cidata", &files);
    if image.len() > MAX_SEED {
        let detail = format!("the cloud-init data takes more than {MAX_SEED} bytes");
        return Err(Problem::new(ProblemCode::Unprocessable, detail));
    }
    Ok(image)
}

fn cloud_config(metadata: &GuestMetadata, spec: &CloudInitSpec) -> Result<String, Problem> {
    let keys = if spec.ssh_authorized_keys.is_empty() {
        &metadata.ssh_authorized_keys
    } else {
        &spec.ssh_authorized_keys
    };
    let user = spec.user.as_ref().or(metadata.user.as_ref());
    let users: Vec<User> = user
        .map(|user| User {
            name: user.as_str(),
            shell: "",
            sudo: "ALL=(ALL) NOPASSWD:ALL",
            // No password fits, and a locked account would refuse keys as well on Alpine.
            lock_passwd: false,
            hashed_passwd: "*",
            ssh_authorized_keys: keys,
        })
        .into_iter()
        .collect();
    let config = yaml(&UserData {
        ssh_authorized_keys: if users.is_empty() { keys } else { &[] },
        users: &users,
    })?;
    let Some(user) = user else {
        return Ok(format!("#cloud-config\n{config}\n"));
    };
    // In a text a quotation mark has a backslash before it, so this is the user's.
    let config = plain(&config).replacen(r#""shell":"""#, &of_distro(user), 1);
    Ok(format!("## template: jinja\n#cloud-config\n{config}\n"))
}

/// Alpine has no other shell, and doas in place of sudo. What `useradd` takes by itself is less than
/// bash everywhere else.
fn of_distro(user: &Name) -> String {
    let alpine = format!(r#""shell":"/bin/ash","doas":["permit nopass {user}"]"#);
    format!(
        r#"{{% if v1.distro == 'alpine' %}}{alpine}{{% else %}}"shell":"/bin/bash"{{% endif %}}"#
    )
}

/// The same JSON, without anything that a template could begin with.
fn plain(json: &str) -> String {
    let mut text = String::with_capacity(json.len());
    let mut rest = json.chars().peekable();
    while let Some(c) = rest.next() {
        // Outside of strings a brace never comes before one of these.
        if c == '{' && matches!(rest.peek(), Some('{' | '%' | '#')) {
            text.push_str("\\u007b");
        } else {
            text.push(c);
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use berth_types::{UnixMillis, VmId};

    use super::*;

    const KEY: &str = "ssh-ed25519 AAAA somebody's \"key\": # {x}";

    fn metadata() -> GuestMetadata {
        GuestMetadata {
            vm: VmId::new(UnixMillis(1_700_000_000_000), [7; 10]),
            name: "web".parse().unwrap(),
            hostname: None,
            ssh_authorized_keys: Vec::new(),
            user: None,
        }
    }

    fn files(spec: &CloudInitSpec) -> (String, String) {
        let image = build(&metadata(), spec, Files::new()).unwrap();
        let text = String::from_utf8_lossy(&image).replace('\0', "");
        let at = text.find("{\"instance-id\"").unwrap();
        let (meta_data, user_data) = text[at..].split_once('}').unwrap();
        (format!("{meta_data}}}"), user_data.to_owned())
    }

    #[test]
    fn keys_go_to_the_user_that_the_spec_names() {
        let spec = CloudInitSpec {
            hostname: Some("db.example.net".into()),
            user: Some("luca".parse().unwrap()),
            ssh_authorized_keys: vec![KEY.into()],
            user_data: None,
        };
        let (meta_data, user_data) = files(&spec);
        insta::assert_snapshot!(format!("{meta_data}\n---\n{user_data}"));
    }

    #[test]
    fn a_key_is_no_part_of_the_template() {
        let key = "ssh-ed25519 AAAA {{{%{# \"shell\":\"\" #}%}}} x";
        let spec = CloudInitSpec {
            user: Some("luca".parse().unwrap()),
            ssh_authorized_keys: vec![key.into()],
            ..CloudInitSpec::default()
        };
        let text = cloud_config(&metadata(), &spec).unwrap();
        let config = text.strip_prefix("## template: jinja\n#cloud-config\n");
        let (before, config) = config.unwrap().split_once("{% if ").unwrap();
        let (condition, config) = config.split_once(" %}").unwrap();
        assert_eq!(condition, "v1.distro == 'alpine'");
        let (alpine, config) = config.split_once("{% else %}").unwrap();
        let (others, after) = config.split_once("{% endif %}").unwrap();
        let rule = serde_json::json!(["permit nopass luca"]);
        for (part, shell, doas) in [
            (alpine, "/bin/ash", rule),
            (others, "/bin/bash", serde_json::Value::Null),
        ] {
            let config = format!("{before}{part}{after}");
            for begins in ["{{", "{%", "{#"] {
                assert!(!config.contains(begins), "{config}");
            }
            let config: serde_json::Value = serde_json::from_str(&config).unwrap();
            let user = &config["users"][0];
            assert_eq!(user["ssh_authorized_keys"], serde_json::json!([key]));
            assert_eq!(user["shell"], shell);
            assert_eq!(user["doas"], doas);
        }
    }

    #[test]
    fn keys_go_to_the_default_user_of_the_image_otherwise() {
        let spec = CloudInitSpec {
            ssh_authorized_keys: vec![KEY.into()],
            ..CloudInitSpec::default()
        };
        let (meta_data, user_data) = files(&spec);
        assert!(
            meta_data.contains(r#""local-hostname":"web""#),
            "{meta_data}"
        );
        let config = user_data.strip_prefix("#cloud-config\n").unwrap();
        let config: serde_json::Value = serde_json::from_str(config).unwrap();
        assert_eq!(config, serde_json::json!({ "ssh_authorized_keys": [KEY] }));
    }

    #[test]
    fn user_data_is_passed_on_as_it_is() {
        let script = "#!/bin/sh\necho 'a: b' > /tmp/x\n";
        let spec = CloudInitSpec {
            user_data: Some(script.into()),
            ..CloudInitSpec::default()
        };
        assert_eq!(files(&spec).1, script);
    }

    #[test]
    fn too_much_data_is_refused() {
        let spec = CloudInitSpec {
            user_data: Some("x".repeat(MAX_SEED)),
            ..CloudInitSpec::default()
        };
        let problem = build(&metadata(), &spec, Files::new()).unwrap_err();
        assert_eq!(problem.status, 422);
    }

    #[tokio::test]
    async fn the_guest_agent_is_beside_the_data_of_the_user() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["vendor-data", "agent.deb"] {
            std::fs::write(directory.path().join(name), format!("this is {name}")).unwrap();
        }
        let agent = agent_files(directory.path()).await.unwrap();
        let image = build(&metadata(), &CloudInitSpec::default(), agent).unwrap();
        let text = String::from_utf8_lossy(&image);
        for part in ["this is vendor-data", "this is agent.deb", "#cloud-config"] {
            assert!(text.contains(part), "{part}");
        }

        let missing = agent_files(&directory.path().join("missing")).await;
        assert_eq!(missing.unwrap_err().status, 500);
    }

    #[test]
    fn what_yaml_does_not_allow_in_a_text_is_escaped() {
        assert_eq!(yaml(&"a\u{85}\u{7f}\né").unwrap(), r#""a\u0085\u007f\né""#);
    }
}
