// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The key of the agent in each container of a template.
//!
//! A template is shared by sandboxes, and Substrate gives an actor no value
//! of its own. So the key is one for each container of the template, the
//! same in each sandbox of this driver, and the driver makes it from its
//! own key. The template puts it in the environment of the container's
//! first process, and the endpoint seals each reply for that container to
//! it. The key opens a reply only: the driver gives one to a request with
//! the token of the actor.

use sha2::{Digest, Sha256};
use wire::{Role, SecretKey};

/// The key of the agent in the container of `role`: SHA-256 of a label, the
/// container's name and the driver's key.
pub fn agent(driver: &SecretKey, role: Role) -> SecretKey {
    let digest = Sha256::new()
        .chain_update("openshell-driver-substrate agent key\n")
        .chain_update(role.name())
        .chain_update("\n")
        .chain_update(driver.hex())
        .finalize();
    format!("{digest:x}")
        .parse()
        .expect("a SHA-256 digest is 64 hexadecimal digits")
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 7748, section 6.1: Alice's key.
    const DRIVER: &str = "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a";

    // Pinned: a change to a key is a change to each template, and an actor
    // of an old template then opens no reply.
    #[test]
    fn each_container_has_its_own_key_of_the_driver() {
        let driver: SecretKey = DRIVER.parse().unwrap();
        let (supervisor, sandbox) = (
            agent(&driver, Role::Supervisor),
            agent(&driver, Role::Sandbox),
        );
        assert_eq!(
            supervisor.hex(),
            "6222ccf3b588296f6778635ab976aca608221b4ff9b91511b05254ac70483861"
        );
        assert_eq!(
            sandbox.hex(),
            "cd7cd4f427a4e37fd1b82fc72db0a550a30fade7a338cce32017d02098f3b675"
        );
        assert_eq!(agent(&driver, Role::Supervisor).hex(), supervisor.hex());

        let other = SecretKey::generate();
        for role in [Role::Supervisor, Role::Sandbox] {
            assert_ne!(agent(&other, role).hex(), agent(&driver, role).hex());
            assert_ne!(agent(&driver, role).hex(), driver.hex());
        }
    }
}
