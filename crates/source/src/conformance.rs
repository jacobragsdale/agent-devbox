//! One behavioural test that every [`SourceHost`] must pass.

use std::collections::BTreeMap;

use agent_devbox_protocol::stamps;
use chrono::TimeZone;

use crate::host::*;
use crate::memory::git_blob_id;

const APP: &str = "conf00000001";

fn author() -> Signature {
    Signature {
        name: "Bob Builder".into(),
        email: "bob@contoso.com".into(),
    }
}

fn files(list: &[(&str, bool, &str)]) -> TreeSource {
    TreeSource::Files(
        list.iter()
            .map(|(path, executable, body)| CommitFile {
                path: (*path).into(),
                executable: *executable,
                content: body.as_bytes().to_vec(),
            })
            .collect(),
    )
}

fn spec(parent: Option<&str>, tree: TreeSource, message: &str, minute: u32) -> CommitSpec {
    CommitSpec {
        parent: parent.map(str::to_string),
        tree,
        author: author(),
        timestamp: chrono::Utc
            .with_ymd_and_hms(2026, 12, 20, 12, minute, 0)
            .unwrap(),
        message: message.into(),
    }
}

pub(crate) async fn run(host: &dyn SourceHost) {
    // Provisioning is keyed on the app ID, never the name or slug.
    let repo = host
        .provision_repo(&ProvisionRepo {
            app_id: APP.into(),
            slug: "conformance".into(),
            description: "conformance test".into(),
        })
        .await
        .unwrap();
    assert!(repo.private, "{}: repository must be private", host.kind());
    assert!(
        !repo.actions_enabled,
        "{}: workflows must be off",
        host.kind()
    );
    assert_eq!(
        repo.properties.get(stamps::REPO_APP_ID).map(String::as_str),
        Some(APP)
    );
    let again = host
        .provision_repo(&ProvisionRepo {
            app_id: APP.into(),
            slug: "renamed".into(),
            description: String::new(),
        })
        .await
        .unwrap();
    assert_eq!(again.id, repo.id);
    assert_eq!(
        again.properties.get(stamps::REPO_SLUG).map(String::as_str),
        Some("conformance")
    );
    assert_eq!(
        host.get_repo(repo.id).await.unwrap().map(|r| r.id),
        Some(repo.id)
    );
    assert_eq!(host.get_repo(987_654_321).await.unwrap(), None);

    let mut live = BTreeMap::new();
    live.insert(stamps::REPO_LIVE_RELEASE.to_string(), "3".to_string());
    host.stamp_repo(repo.id, &live).await.unwrap();
    let stamped = host.get_repo(repo.id).await.unwrap().unwrap();
    assert_eq!(
        stamped
            .properties
            .get(stamps::REPO_LIVE_RELEASE)
            .map(String::as_str),
        Some("3")
    );
    assert_eq!(
        stamped
            .properties
            .get(stamps::REPO_APP_ID)
            .map(String::as_str),
        Some(APP)
    );
    let listed = host.list_app_repos().await.unwrap();
    assert!(
        listed.iter().any(|r| r.id == repo.id),
        "{}: list_app_repos",
        host.kind()
    );

    // A fresh repository has no draft.
    assert_eq!(host.read_ref(repo.id, "draft").await.unwrap(), None);
    assert!(host
        .list_commits(repo.id, "draft", 10)
        .await
        .unwrap()
        .is_empty());

    // The same spec is one commit.
    let first_tree = files(&[
        ("README.md", false, "one"),
        ("bin/run.sh", true, "#!/bin/sh\necho hi\n"),
        ("src/app/main.py", false, "print('a')\n"),
    ]);
    let c1 = host
        .create_commit(repo.id, &spec(None, first_tree.clone(), "first", 0))
        .await
        .unwrap();
    let retry = host
        .create_commit(repo.id, &spec(None, first_tree, "first", 0))
        .await
        .unwrap();
    assert_eq!(
        c1,
        retry,
        "{}: a repeated spec must be one commit",
        host.kind()
    );

    assert_eq!(
        host.advance_ref(repo.id, "draft", None, &c1).await.unwrap(),
        RefAdvance::Advanced
    );
    assert_eq!(
        host.advance_ref(repo.id, "draft", None, &c1).await.unwrap(),
        RefAdvance::AlreadyAt
    );
    assert_eq!(
        host.read_ref(repo.id, "draft").await.unwrap(),
        Some(c1.clone())
    );

    let tree1 = host.read_tree(repo.id, &c1).await.unwrap();
    let summary: Vec<(&str, bool, u64)> = tree1
        .iter()
        .map(|e| (e.path.as_str(), e.executable, e.size))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("README.md", false, 3),
            ("bin/run.sh", true, 18),
            ("src/app/main.py", false, 11)
        ]
    );
    assert_eq!(tree1[0].blob_id, git_blob_id(b"one"));

    // The next save omits a path, which deletes it, and keeps the executable bit.
    let c2 = host
        .create_commit(
            repo.id,
            &spec(
                Some(&c1),
                files(&[
                    ("README.md", false, "two"),
                    ("bin/run.sh", true, "#!/bin/sh\necho hi\n"),
                ]),
                "second",
                1,
            ),
        )
        .await
        .unwrap();
    let stray = host
        .create_commit(
            repo.id,
            &spec(
                Some(&c1),
                files(&[("README.md", false, "stray")]),
                "stray",
                2,
            ),
        )
        .await
        .unwrap();
    assert_ne!(c2, stray);
    assert_eq!(
        host.advance_ref(repo.id, "draft", Some(&c1), &c2)
            .await
            .unwrap(),
        RefAdvance::Advanced
    );
    // Refs never force: a stale expectation is a conflict and moves nothing.
    assert_eq!(
        host.advance_ref(repo.id, "draft", Some(&c1), &stray)
            .await
            .unwrap(),
        RefAdvance::Conflict {
            actual: Some(c2.clone())
        }
    );
    assert_eq!(
        host.advance_ref(repo.id, "draft", None, &stray)
            .await
            .unwrap(),
        RefAdvance::Conflict {
            actual: Some(c2.clone())
        }
    );
    assert_eq!(
        host.read_ref(repo.id, "draft").await.unwrap(),
        Some(c2.clone())
    );

    assert_eq!(
        host.read_file(repo.id, &c2, "README.md").await.unwrap(),
        Some(b"two".to_vec())
    );
    assert_eq!(
        host.read_file(repo.id, &c2, "src/app/main.py")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        host.read_file(repo.id, &c1, "src/app/main.py")
            .await
            .unwrap(),
        Some(b"print('a')\n".to_vec())
    );
    let tree2 = host.read_tree(repo.id, &c2).await.unwrap();
    assert_eq!(tree2.len(), 2);
    assert!(tree2.iter().any(|e| e.path == "bin/run.sh" && e.executable));

    // Restore appends a commit carrying an earlier tree.
    let c3 = host
        .create_commit(
            repo.id,
            &spec(
                Some(&c2),
                TreeSource::CopyOf(c1.clone()),
                "restore first",
                3,
            ),
        )
        .await
        .unwrap();
    assert_eq!(host.read_tree(repo.id, &c3).await.unwrap(), tree1);
    assert_eq!(
        host.advance_ref(repo.id, "draft", Some(&c2), &c3)
            .await
            .unwrap(),
        RefAdvance::Advanced
    );

    // A branch only fast-forwards. `stray` does not descend from `c3`: with the right
    // expectation the host refuses the move, with a stale one it reports the conflict.
    let backwards = host.advance_ref(repo.id, "draft", Some(&c3), &stray).await;
    assert!(
        matches!(backwards, Err(SourceError::Denied(_))),
        "{}: a non-fast-forward move must be Denied, got {backwards:?}",
        host.kind()
    );
    let backwards = host.advance_ref(repo.id, "draft", Some(&c3), &c1).await;
    assert!(
        matches!(backwards, Err(SourceError::Denied(_))),
        "{}: moving back to an ancestor must be Denied, got {backwards:?}",
        host.kind()
    );
    assert_eq!(
        host.advance_ref(repo.id, "draft", Some(&c2), &stray)
            .await
            .unwrap(),
        RefAdvance::Conflict {
            actual: Some(c3.clone())
        }
    );
    assert_eq!(
        host.read_ref(repo.id, "draft").await.unwrap(),
        Some(c3.clone())
    );

    let log = host.list_commits(repo.id, "draft", 10).await.unwrap();
    let ids: Vec<&str> = log.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, vec![c3.as_str(), c2.as_str(), c1.as_str()]);
    assert_eq!(log[0].message, "restore first");
    assert_eq!(log[0].parent.as_deref(), Some(c2.as_str()));
    assert_eq!(log[0].author, author());
    assert_eq!(
        log[0].timestamp,
        chrono::Utc
            .with_ymd_and_hms(2026, 12, 20, 12, 3, 0)
            .unwrap()
    );
    assert_eq!(log[2].parent, None);
    assert_eq!(
        host.list_commits(repo.id, "draft", 2).await.unwrap().len(),
        2
    );

    // Unknown objects are NotFound, not empty.
    let missing = "0123456789abcdef0123456789abcdef01234567";
    assert!(matches!(
        host.create_commit(repo.id, &spec(Some(missing), files(&[]), "x", 4))
            .await,
        Err(SourceError::NotFound(_))
    ));
    assert!(matches!(
        host.read_tree(repo.id, missing).await,
        Err(SourceError::NotFound(_))
    ));
    assert!(matches!(
        host.advance_ref(repo.id, "draft", Some(&c3), missing).await,
        Err(SourceError::NotFound(_))
    ));

    // One build per release ID.
    let dispatch = BuildDispatch {
        release_id: "conf-release-1".into(),
        app_id: APP.into(),
        repo_id: repo.id,
        source_commit: c3.clone(),
        template_version: "2026.12".into(),
    };
    assert_eq!(host.find_build("conf-release-1").await.unwrap(), None);
    host.dispatch_build(&dispatch).await.unwrap();
    host.dispatch_build(&dispatch).await.unwrap();
    let run = host.find_build("conf-release-1").await.unwrap().unwrap();
    assert_eq!(run.release_id, "conf-release-1");
    assert_eq!(run.state, BuildRunState::Queued);
    assert_eq!(run.run_attempt, 1);
    assert_eq!(run.message, None);
    assert_eq!(host.find_build("conf-release-2").await.unwrap(), None);
}

#[tokio::test]
async fn memory_host_conforms() {
    run(&crate::memory::MemoryHost::new()).await;
}
