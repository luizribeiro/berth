//! Which Unix accounts of this node may use berth, and as whom.

use std::collections::BTreeSet;

use berth_api::{Problem, ProblemCode};
use berth_auth::{KeyDirectory, Principal, UserVia};
use berth_privd_proto::HostMode;
use berth_service::Deps;
use berth_types::{Name, NodeId};

/// The account that applies the manifest of the node, and the service that it is.
const CONVERGER: (&str, &str) = ("berth-converge", "nix");

pub struct Accounts {
    admins: BTreeSet<u32>,
    converger: Option<u32>,
}

/// Looks for an account the way `getpwnam` does, for the ones that are in the file.
fn uid_of(account: &str, passwd: &str) -> Option<u32> {
    let mut lines = passwd.lines().map(|line| line.split(':'));
    lines.find_map(|mut fields| {
        let (name, _password, uid) = (fields.next()?, fields.next()?, fields.next()?);
        (name == account).then(|| uid.parse().ok())?
    })
}

impl Accounts {
    pub fn of_host(deps: &Deps) -> Self {
        let configured = &deps.config.local_admins;
        match deps.host.mode() {
            HostMode::User => Self::new(rustix::process::geteuid().as_raw(), configured, None),
            HostMode::System => {
                let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_else(|error| {
                    tracing::error!(%error, "cannot look for the account of the converger");
                    String::new()
                });
                Self::new(0, configured, uid_of(CONVERGER.0, &passwd))
            }
        }
    }

    pub fn new(runs_berth: u32, configured: &BTreeSet<u32>, converger: Option<u32>) -> Self {
        let mut admins = configured.clone();
        admins.insert(runs_berth);
        Self { admins, converger }
    }

    pub fn principal(
        &self,
        node: NodeId,
        uid: u32,
        keys: &dyn KeyDirectory,
    ) -> Result<Principal, Problem> {
        if self.admins.contains(&uid) {
            return Ok(Principal::LocalAdmin {
                node,
                uid,
                manifest: None,
            });
        }
        if self.converger == Some(uid) {
            let name = CONVERGER.1.parse();
            let name = name.unwrap_or_else(|_| Name::default_project());
            return Ok(Principal::Service { name, node });
        }
        let user = keys.local_user(&node, uid).ok_or_else(|| {
            let detail = format!("the Unix user {uid} may not use berth on this node");
            Problem::new(ProblemCode::Forbidden, detail)
        })?;
        Ok(Principal::User {
            user,
            via: UserVia::LocalSocket { node, uid },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        NoKeys,
        testing::{node, setup, user_with_account},
    };

    #[test]
    fn an_account_is_found_by_its_whole_name() {
        let passwd = "root:x:0:0:root:/root:/bin/sh\n\
            berth-converge-old:x:7:7::/:/bin/false\n\
            broken\n\
            berth-converge:x:960:960::/var/empty:/bin/false\n";
        assert_eq!(uid_of("berth-converge", passwd), Some(960));
        assert_eq!(uid_of("root", passwd), Some(0));
        assert_eq!(uid_of("berth", passwd), None);
        assert_eq!(uid_of("broken", passwd), None);
        assert_eq!(uid_of("a", "a:x:-1:0"), None);
    }

    #[tokio::test]
    async fn an_account_is_an_administrator_the_converger_a_user_or_nobody() {
        let setup = setup().await;
        setup.fleet.put("alice", &user_with_account("home", 1001));
        let accounts = Accounts::new(0, &[7].into(), Some(960));
        let me = node(&setup);
        let roster = setup.roster();
        let who = |uid| accounts.principal(me, uid, &*roster);
        for admin in [0, 7] {
            let principal = who(admin).unwrap();
            assert!(matches!(principal, Principal::LocalAdmin { uid, .. } if uid == admin));
        }
        let Principal::Service { name, .. } = who(960).unwrap() else {
            panic!("the converger is somebody else");
        };
        assert_eq!(name.as_str(), "nix");
        let Principal::User { user, via } = who(1001).unwrap() else {
            panic!("alice is somebody else");
        };
        assert_eq!(user.as_str(), "alice");
        assert_eq!(
            via,
            UserVia::LocalSocket {
                node: me,
                uid: 1001
            }
        );
        assert_eq!(who(1002).unwrap_err().code, ProblemCode::Forbidden);
        // An account means something only on the node that the policy names.
        let elsewhere = accounts.principal(NodeId::new([9; 16]), 1001, &*roster);
        assert_eq!(elsewhere.unwrap_err().code, ProblemCode::Forbidden);
        let nobody = accounts.principal(me, 1001, &NoKeys(me));
        assert_eq!(nobody.unwrap_err().code, ProblemCode::Forbidden);
    }
}
