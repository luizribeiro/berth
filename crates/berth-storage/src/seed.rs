//! The NoCloud data source of cloud-init: a volume labelled `cidata` with two files.

use berth_api::{Problem, ProblemCode};
use berth_privd_proto::MAX_SEED;
use berth_spec::CloudInitSpec;
use berth_types::GuestMetadata;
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

pub fn build(metadata: &GuestMetadata, spec: &CloudInitSpec) -> Result<Vec<u8>, Problem> {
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
    let files = [
        ("meta-data", meta_data.as_bytes()),
        ("user-data", user_data.as_bytes()),
    ];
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
            shell: "/bin/bash",
            sudo: "ALL=(ALL) NOPASSWD:ALL",
            lock_passwd: true,
            ssh_authorized_keys: keys,
        })
        .into_iter()
        .collect();
    let config = yaml(&UserData {
        ssh_authorized_keys: if users.is_empty() { keys } else { &[] },
        users: &users,
    })?;
    Ok(format!("#cloud-config\n{config}\n"))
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
        let image = build(&metadata(), spec).unwrap();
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
        let problem = build(&metadata(), &spec).unwrap_err();
        assert_eq!(problem.status, 422);
    }

    #[test]
    fn what_yaml_does_not_allow_in_a_text_is_escaped() {
        assert_eq!(yaml(&"a\u{85}\u{7f}\né").unwrap(), r#""a\u0085\u007f\né""#);
    }
}
