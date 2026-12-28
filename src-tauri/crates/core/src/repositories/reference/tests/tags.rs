//! Creating, signing and deleting tags.

use super::*;
use crate::repositories::signing::fixture::SigningFixture;
use crate::repositories::signing::{
    verify_signature, RepositorySignatureStatus, RepositoryVerifySignatureRequest, SignedObjectKind,
};
use RepositoryReferenceFailureReason as Reason;

fn create(name: &str, commit: &str, message: &str) -> Value {
    json!({
        "kind": "create-tag", "name": name, "message": message,
        "startPoint": { "kind": "commit", "commitId": commit }
    })
}

#[tokio::test]
async fn creates_annotated_tags_with_blank_and_multiline_messages_and_exposes_tag_details() {
    let repository = TempRepo::with_commit().await;
    let commit = repository.head().await;

    let result = apply(&repository, create("light", &commit, "")).await;
    assert_applied(&result);
    assert_eq!(result.message(), "Created annotated tag 'light'.");
    assert_eq!(repository.git(&["cat-file", "-t", "refs/tags/light"]).await, "tag");
    assert_eq!(repository.git(&["rev-parse", "refs/tags/light^{commit}"]).await, commit);
    let contents = ["for-each-ref", "--format=%(contents)", "refs/tags/light"];
    assert_eq!(output(&repository, &contents).await, None);

    // Windows line endings and surrounding blank lines are normalized before Git sees the message.
    let message = "\r\nrelease notes\r\n# keeps this line\n\n";
    assert_applied(&apply(&repository, create("annotated", &commit, message)).await);
    assert_eq!(repository.git(&["cat-file", "-t", "refs/tags/annotated"]).await, "tag");
    // `--cleanup=whitespace` keeps the comment line the user typed; only trailing space is removed.
    let contents = ["tag", "--list", "--format=%(contents)", "annotated"];
    assert_eq!(
        output(&repository, &contents).await.as_deref(),
        Some("release notes\n# keeps this line\n")
    );
    assert_eq!(repository.git(&["rev-list", "-1", "refs/tags/annotated"]).await, commit);
    let current = context(&repository).await;
    let details = current.tags.iter().find(|tag| tag.name == "annotated").unwrap();
    assert_eq!(details.tagger.as_deref(), Some("Test Author <author@example.test>"));
    assert_eq!(details.message, "release notes\n# keeps this line\n");
    let tagged_at = details.tagged_at.as_deref().unwrap();
    assert_eq!(&tagged_at[10..11], "T", "{tagged_at}");
}

#[tokio::test]
async fn refuses_a_duplicate_tag_name_and_deletes_an_existing_tag() {
    let repository = TempRepo::with_commit().await;
    let commit = repository.head().await;
    repository.git(&["tag", "v1"]).await;
    let duplicate = apply(&repository, create("v1", &commit, "")).await;
    let (message, _) = assert_blocked(&duplicate, Reason::Exists, false);
    assert_eq!(message, "A tag named 'v1' already exists.");

    let delete = json!({ "kind": "delete-tag", "fullName": "refs/tags/v1" });
    let result = apply(&repository, delete.clone()).await;
    assert_applied(&result);
    assert_eq!(result.message(), "Deleted tag 'v1'.");
    assert_eq!(output(&repository, &["tag", "--list"]).await, None);
    assert_blocked(&apply(&repository, delete).await, Reason::NotFound, false);
}

#[tokio::test]
async fn creates_a_tag_on_a_name_with_a_slash_dots_and_a_dash() {
    let repository = TempRepo::with_commit().await;
    let commit = repository.head().await;
    assert_applied(&apply(&repository, create("release/v1.0-rc1", &commit, "")).await);
    assert_eq!(repository.git(&["tag", "--list"]).await, "release/v1.0-rc1");
}

#[tokio::test]
async fn a_missing_tagger_identity_is_reported_without_gits_output() {
    let repository = TempRepo::with_commit().await;
    let commit = repository.head().await;
    repository.git(&["config", "user.name", ""]).await;
    repository.git(&["config", "user.email", ""]).await;
    let result = apply(&repository, create("v1", &commit, "")).await;
    assert_blocked(&result, Reason::Identity, false);
    assert_eq!(result.output(), "");
    assert_eq!(output(&repository, &["tag", "--list"]).await, None);
}

async fn verify(fixture: &SigningFixture, tag: &str) -> RepositorySignatureStatus {
    let request = RepositoryVerifySignatureRequest {
        id: fixture.repository_id.clone(),
        object_id: fixture.run(&["rev-parse", tag]).await,
        kind: SignedObjectKind::Tag,
    };
    verify_signature(&*fixture.runner, &fixture.cwd, &request)
        .await
        .unwrap()
        .status
}

fn signed(name: &str, commit: &str, signing: &str) -> Value {
    let mut value = create(name, commit, "");
    value["signing"] = json!(signing);
    value
}

#[tokio::test]
async fn signs_a_tag_with_the_configured_key() {
    let Some(fixture) = SigningFixture::create().await else {
        return;
    };
    let commit = fixture.run(&["rev-parse", "HEAD"]).await;
    let input = request(&*fixture.runner, &fixture.cwd, signed("signed-tag", &commit, "gpg")).await;
    let result = apply_input(&*fixture.runner, &input).await;
    assert_applied(&result);
    assert_eq!(result.output(), "");
    assert_eq!(
        verify(&fixture, "refs/tags/signed-tag").await,
        RepositorySignatureStatus::Valid
    );
}

#[tokio::test]
async fn reports_an_unavailable_signing_key_without_disclosing_signer_output() {
    let Some(fixture) = SigningFixture::create().await else {
        return;
    };
    fixture.run(&["config", "user.signingkey", &"0".repeat(40)]).await;
    let commit = fixture.run(&["rev-parse", "HEAD"]).await;
    let runner = &*fixture.runner;
    let input = request(runner, &fixture.cwd, signed("unavailable-key", &commit, "gpg")).await;
    let result = apply_input(runner, &input).await;
    let (message, _) = assert_blocked(&result, Reason::Other, false);
    assert_eq!(
        message,
        "Signing failed or was cancelled. Check the configured key and native GPG agent before retrying."
    );
    assert_eq!(result.output(), "");
    assert_eq!(fixture.run(&["tag", "--list"]).await, "");

    // An explicit choice not to sign overrides the configuration.
    fixture.run(&["config", "tag.gpgsign", "true"]).await;
    let input = request(runner, &fixture.cwd, signed("unavailable-key", &commit, "unsigned")).await;
    assert_applied(&apply_input(runner, &input).await);
    assert_eq!(
        verify(&fixture, "refs/tags/unavailable-key").await,
        RepositorySignatureStatus::Unsigned
    );
    // Inheriting it does not.
    let input = request(runner, &fixture.cwd, signed("inherited", &commit, "inherit")).await;
    assert_blocked(&apply_input(runner, &input).await, Reason::Other, false);
}
