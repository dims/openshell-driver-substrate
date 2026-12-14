// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What a driver that starts again does with its records.

use super::*;

#[tokio::test]
async fn reap_orphans_drops_the_entry_of_an_actor_that_is_gone() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.create("s2").await.unwrap();
    // s2 goes away with no delete through the driver.
    substrate::ActorWriter::delete_actor(
        &*f.fake,
        ateapi::DeleteActorRequest {
            actor: Some(ateapi::ObjectRef {
                atespace: config().substrate.atespace,
                name: "s2".to_string(),
            }),
            options: None,
        },
    )
    .await
    .unwrap();

    f.fake
        .fail_next("ListActors", Status::unavailable("no connection"));
    f.driver.reap_orphans().await.unwrap_err();
    assert!(f.driver.registry.holds("s2"), "a failed list drops nothing");

    assert_eq!(f.driver.reap_orphans().await.unwrap(), 1);
    let names = f.driver.registry.names();
    assert_eq!(names.keys().collect::<Vec<_>>(), ["s1"]);
}
