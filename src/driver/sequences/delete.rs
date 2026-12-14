// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The sequences of a delete.

use super::*;

#[tokio::test]
async fn delete_removes_the_actor_and_the_report() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    let reported = f
        .tickets
        .report("s1", "uid-1", None, "no child".to_string());
    assert_eq!(reported, Reported::First);
    f.fake.take_calls();
    let mut notices = f.driver.notices.subscribe();

    assert!(f.delete("s1").await.unwrap());
    assert_eq!(f.fake.take_calls(), ["DeleteActor s1"]);
    assert!(matches!(notices.try_recv(), Ok(Notice::Deleting(id)) if id == "s1"));
    assert_eq!(f.state("s1"), None);
    assert_eq!(f.tickets.failed("s1", "uid-1"), None);
    assert!(!f.driver.registry.holds("s1"));

    assert!(!f.delete("s1").await.unwrap(), "the actor is gone");
}

#[tokio::test]
async fn a_failed_delete_names_the_sandbox_to_the_watch_loops_and_keeps_its_entry() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let mut notices = f.driver.notices.subscribe();
    f.fake
        .fail_next("DeleteActor", Status::unavailable("no connection"));
    let err = f.delete("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert!(matches!(notices.try_recv(), Ok(Notice::Deleting(id)) if id == "s1"));
    assert!(f.driver.registry.holds("s1"));
}
