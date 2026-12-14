// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The key of the agent in the container of a template.
//!
//! A template is shared by sandboxes, and Substrate gives an actor no value
//! of its own. So the key is one for the container of the template, the
//! same in each sandbox of this driver, and the driver makes it from its
//! own key. The template puts it in the environment of the container's
//! first process. The agent seals each request with it, and the endpoint
//! takes a request of an actor's token only in a box from the key.

use sha2::{Digest, Sha256};
use wire::SecretKey;

/// The key of the agent in the container of a template: SHA-256 of a
/// label, the container's name and the driver's key.
pub fn agent(driver: &SecretKey) -> SecretKey {
    let digest = Sha256::new()
        .chain_update("openshell-driver-substrate agent key\nsandbox\n")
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

    // Pinned: a change to the key is a change to each template, and the
    // driver then opens no request of the agent of an old template.
    #[test]
    fn the_container_has_a_key_of_the_driver() {
        let driver: SecretKey = DRIVER.parse().unwrap();
        assert_eq!(
            agent(&driver).hex(),
            "cd7cd4f427a4e37fd1b82fc72db0a550a30fade7a338cce32017d02098f3b675"
        );

        let other = SecretKey::generate();
        assert_ne!(agent(&other).hex(), agent(&driver).hex());
        assert_ne!(agent(&driver).hex(), driver.hex());
    }
}
