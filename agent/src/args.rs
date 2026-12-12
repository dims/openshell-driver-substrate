// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The agent's arguments. The driver writes them into the template of each
//! actor, so the agent holds no path and no address of its own. The key of
//! the container is not one of them: each process of a container can read
//! the arguments of the first one.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::net::SocketAddrV4;
use std::path::PathBuf;
use std::str::FromStr;

use wire::{PublicKey, Role};

use crate::rootphase::RootPhase;

pub const USAGE: &str = "\
usage: agent supervisor|sandbox --endpoint HOST:PORT --driver-key KEY --actor-uid-file FILE --egress-ca-file FILE --dns ADDRESS:PORT --probe-port PORT
       the sandbox role also takes --uid UID --gid GID --resolver-file FILE --nameserver ADDRESS --private-dir DIR --public-dir DIR --workdir DIR";

#[derive(Debug, PartialEq)]
pub struct Args {
    pub role: Role,
    /// The driver's endpoint, as the egress rule of the actor names it.
    pub endpoint: Endpoint,
    /// The driver's key: each request is sealed to it, and each reply from it.
    pub driver_key: PublicKey,
    /// Where Substrate writes the uid of this actor.
    pub actor_uid_file: PathBuf,
    /// Where Substrate writes the CA of its egress, which answers the TLS
    /// to the endpoint.
    pub egress_ca_file: PathBuf,
    /// Substrate's resolver in the actor.
    pub dns: SocketAddrV4,
    /// Where the wakeup probe of this container asks.
    pub probe_port: u16,
    /// The start of the sandbox container.
    pub root: Option<RootPhase>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
}

impl FromStr for Endpoint {
    type Err = String;

    fn from_str(endpoint: &str) -> Result<Self, String> {
        let (host, port) = endpoint
            .rsplit_once(':')
            .filter(|(host, _)| !host.is_empty())
            .ok_or("not HOST:PORT")?;
        Ok(Self {
            host: host.to_string(),
            port: port.parse().map_err(|e| format!("the port: {e}"))?,
        })
    }
}

struct Flags(BTreeMap<String, String>);

impl Flags {
    fn take<T: FromStr<Err: Display>>(&mut self, name: &str) -> Result<T, String> {
        let value = self.0.remove(name).ok_or(format!("{name} is missing"))?;
        value.parse().map_err(|e| format!("{name} {value}: {e}"))
    }

    /// A uid or a gid of the workload. The drop of the root phase must
    /// leave root, and setresuid(2) reads 4294967295 as no change.
    fn identity(&mut self, name: &str) -> Result<u32, String> {
        match self.take(name)? {
            0 => Err(format!("{name} 0: the workload does not run as root")),
            id @ u32::MAX => Err(format!("{name} {id}: the kernel reads it as no change")),
            id => Ok(id),
        }
    }
}

impl Args {
    /// The arguments after the program's name: the role, then pairs of a
    /// name and a value.
    pub fn parse(words: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut words = words.into_iter();
        let role: Role = words.next().ok_or("the role is missing")?.parse()?;
        let mut flags = Flags(BTreeMap::new());
        while let Some(name) = words.next() {
            let value = words.next().ok_or(format!("{name} has no value"))?;
            if flags.0.insert(name.clone(), value).is_some() {
                return Err(format!("{name} is there two times"));
            }
        }
        let args = Self {
            role,
            endpoint: flags.take("--endpoint")?,
            driver_key: flags.take("--driver-key")?,
            actor_uid_file: flags.take("--actor-uid-file")?,
            egress_ca_file: flags.take("--egress-ca-file")?,
            dns: flags.take("--dns")?,
            probe_port: flags.take("--probe-port")?,
            root: match role {
                Role::Supervisor => None,
                Role::Sandbox => Some(RootPhase {
                    resolver: flags.take("--resolver-file")?,
                    nameserver: flags.take("--nameserver")?,
                    uid: flags.identity("--uid")?,
                    gid: flags.identity("--gid")?,
                    private: flags.take("--private-dir")?,
                    public: flags.take("--public-dir")?,
                    workdir: flags.take("--workdir")?,
                }),
            },
        };
        match flags.0.keys().next() {
            Some(name) => Err(format!(
                "{name} is not an argument of the {} role",
                role.name()
            )),
            None => Ok(args),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a";

    fn words(role: &str, more: &[&str]) -> Vec<String> {
        let common = [
            "--endpoint",
            "openshell-driver.openshell.svc.cluster.local:17790",
            "--driver-key",
            KEY,
            "--actor-uid-file",
            "/run/ate/actor-uid",
            "--egress-ca-file",
            "/run/ate/egress-ca.pem",
            "--dns",
            "169.254.17.1:53",
            "--probe-port",
            "17901",
        ];
        std::iter::once(role)
            .chain(common)
            .chain(more.iter().copied())
            .map(str::to_string)
            .collect()
    }

    const ROOT: [&str; 14] = [
        "--uid",
        "1000",
        "--gid",
        "1001",
        "--resolver-file",
        "/etc/resolv.conf",
        "--nameserver",
        "127.0.0.53",
        "--private-dir",
        "/.openshell/channel/sandbox",
        "--public-dir",
        "/run/openshell-supervisor-ca",
        "--workdir",
        "/sandbox",
    ];

    #[test]
    fn each_role_has_its_arguments() {
        let supervisor = Args::parse(words("supervisor", &[])).unwrap();
        assert_eq!(
            supervisor,
            Args {
                role: Role::Supervisor,
                endpoint: Endpoint {
                    host: "openshell-driver.openshell.svc.cluster.local".to_string(),
                    port: 17790,
                },
                driver_key: KEY.parse().unwrap(),
                actor_uid_file: "/run/ate/actor-uid".into(),
                egress_ca_file: "/run/ate/egress-ca.pem".into(),
                dns: "169.254.17.1:53".parse().unwrap(),
                probe_port: 17901,
                root: None,
            }
        );
        let sandbox = Args::parse(words("sandbox", &ROOT)).unwrap();
        assert_eq!(sandbox.role, Role::Sandbox);
        assert_eq!(
            sandbox.root,
            Some(RootPhase {
                resolver: "/etc/resolv.conf".into(),
                nameserver: "127.0.0.53".to_string(),
                uid: 1000,
                gid: 1001,
                private: "/.openshell/channel/sandbox".into(),
                public: "/run/openshell-supervisor-ca".into(),
                workdir: "/sandbox".into(),
            })
        );
    }

    #[test]
    fn a_wrong_argument_has_a_text() {
        let error = |words: Vec<String>| Args::parse(words).unwrap_err();
        assert_eq!(error(vec![]), "the role is missing");
        assert_eq!(error(words("launcher", &[])), "\"launcher\" is not a role");
        assert_eq!(
            error(words("supervisor", &ROOT)),
            "--gid is not an argument of the supervisor role"
        );
        assert_eq!(error(words("sandbox", &ROOT[2..])), "--uid is missing");
        let mut no_ca = words("supervisor", &[]);
        no_ca.retain(|word| !word.contains("egress-ca"));
        assert_eq!(error(no_ca), "--egress-ca-file is missing");
        assert_eq!(
            error(words("supervisor", &["--probe-port"])),
            "--probe-port has no value"
        );
        assert_eq!(
            error(words("supervisor", &["--dns", "169.254.17.1:53"])),
            "--dns is there two times"
        );
        let mut root = ROOT;
        root[1] = "0";
        assert_eq!(
            error(words("sandbox", &root)),
            "--uid 0: the workload does not run as root"
        );
        root[1] = "4294967295";
        assert_eq!(
            error(words("sandbox", &root)),
            "--uid 4294967295: the kernel reads it as no change"
        );
        root[1] = "1000";
        root[3] = "0";
        assert_eq!(
            error(words("sandbox", &root)),
            "--gid 0: the workload does not run as root"
        );
        for endpoint in ["driver", ":17790", "driver:port", "driver:70000"] {
            let mut words = words("supervisor", &[]);
            words[2] = endpoint.to_string();
            assert!(
                error(words).starts_with(&format!("--endpoint {endpoint}: ")),
                "{endpoint}"
            );
        }
    }
}
