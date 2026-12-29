//! The AI requests and results as they cross IPC (`src/common/ipc/ai.ts`).

use serde::{Deserialize, Serialize};

use crate::ai::agent_provider::AiProviderId;
use crate::ai::ollama_provider::is_ai_model;
use crate::ipc::strict;
use crate::ipc::validate::{check, is_ecmascript_whitespace, is_object_id, is_uuid, len_between, Validate, Validation};
use crate::stores::support::trimmed;
use crate::text::contract_len;

/// Longest custom prompt, in code points.
const PROMPT_LIMIT: usize = 3000;

/// `defaultAiPrompts.commit`.
pub const DEFAULT_COMMIT_PROMPT: &str = "Write a concise Git commit message for the supplied diff. Return only a subject line, then an optional blank line and body.";

/// `defaultAiPrompts.review`.
pub const DEFAULT_REVIEW_PROMPT: &str = "Review the supplied Git diff for concrete bugs and regressions. Cite paths and changed lines, explain impact, and distinguish uncertainty.";

fn default_commit_prompt() -> String {
    DEFAULT_COMMIT_PROMPT.to_owned()
}

fn default_review_prompt() -> String {
    DEFAULT_REVIEW_PROMPT.to_owned()
}

fn enabled() -> bool {
    true
}

/// A prompt is trimmed when it is read, so its length is that of the trimmed text.
fn is_prompt(value: &str) -> bool {
    (1..=PROMPT_LIMIT).contains(&contract_len(value)) && !value.contains('\0')
}

fn request_id(value: &str) -> Validation {
    len_between(value, 1, 128, "AI request id")
}

/// The provider whose models can be listed: `z.literal('ollama')`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ListedProvider {
    Ollama,
}

/// `aiListModelsRequestSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiListModelsRequest {
    pub provider: ListedProvider,
}

impl Validate for AiListModelsRequest {
    fn validate(&self) -> Validation {
        Ok(())
    }
}

/// The public choices of the user, which may be remembered (`aiConfigurationSchema`). It never
/// holds a credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AiConfiguration {
    #[serde(default)]
    pub provider: AiProviderId,
    pub model: String,
    #[serde(default = "default_commit_prompt", deserialize_with = "trimmed")]
    pub commit_prompt: String,
    #[serde(default = "default_review_prompt", deserialize_with = "trimmed")]
    pub review_prompt: String,
    #[serde(default)]
    pub remember: bool,
}

impl AiConfiguration {
    /// The defaults of the contract for everything but the model.
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            provider: AiProviderId::default(),
            model: model.into(),
            commit_prompt: default_commit_prompt(),
            review_prompt: default_review_prompt(),
            remember: false,
        }
    }
}

impl Validate for AiConfiguration {
    fn validate(&self) -> Validation {
        check(is_ai_model(&self.model), "AI model")?;
        check(is_prompt(&self.commit_prompt), "commit prompt")?;
        check(is_prompt(&self.review_prompt), "review prompt")
    }
}

/// `aiConfigureSchema`: the configuration, and which files to ask for again. A credential is not
/// part of it: the user selects a file, and only the backend reads it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AiConfigure {
    #[serde(default)]
    pub provider: AiProviderId,
    pub model: String,
    #[serde(default = "default_commit_prompt", deserialize_with = "trimmed")]
    pub commit_prompt: String,
    #[serde(default = "default_review_prompt", deserialize_with = "trimmed")]
    pub review_prompt: String,
    #[serde(default)]
    pub remember: bool,
    #[serde(default)]
    pub select_executable: bool,
    #[serde(default = "enabled")]
    pub replace_key: bool,
}

impl AiConfigure {
    /// The defaults of the contract for everything but the provider and the model.
    pub fn new(provider: AiProviderId, model: impl Into<String>) -> Self {
        Self {
            provider,
            model: model.into(),
            commit_prompt: default_commit_prompt(),
            review_prompt: default_review_prompt(),
            remember: false,
            select_executable: false,
            replace_key: true,
        }
    }

    /// What is kept of the request once the setup succeeds.
    pub fn configuration(&self) -> AiConfiguration {
        AiConfiguration {
            provider: self.provider,
            model: self.model.clone(),
            commit_prompt: self.commit_prompt.clone(),
            review_prompt: self.review_prompt.clone(),
            remember: self.remember,
        }
    }
}

impl Validate for AiConfigure {
    fn validate(&self) -> Validation {
        self.configuration().validate()
    }
}

/// Where the activation and the credential live: `z.literal('session')`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AiStorage {
    Session,
}

/// `aiSettingsSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AiSettings {
    pub enabled: bool,
    pub provider: AiProviderId,
    /// `None` until a provider was configured, in this session or a remembered one.
    pub model: Option<String>,
    pub storage: AiStorage,
    pub remember: bool,
    pub commit_prompt: String,
    pub review_prompt: String,
    pub executable: Option<String>,
}

/// What the material is taken from (`aiTargetSchema`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum AiTarget {
    /// The index against `HEAD`, for a commit message. The braces matter: serde does not refuse
    /// unknown fields on a unit variant.
    Staged {},
    /// The index against the first parent of `HEAD`, for the message of an amended commit.
    Amend {},
    /// Two revisions, or the merge base of the two and the head, for a review.
    Range {
        base: String,
        head: String,
        merge_base: bool,
    },
}

/// A full object ID or a full branch reference. Anything Git could read as an option or as a
/// revision expression by itself is refused here.
fn is_revision(value: &str) -> bool {
    let length = contract_len(value);
    let branch = ["refs/heads/", "refs/remotes/"]
        .iter()
        .find_map(|prefix| value.strip_prefix(prefix));
    (1..=1024).contains(&length)
        && (is_object_id(value)
            || branch.is_some_and(|name| {
                !name.is_empty() && !name.contains(|character| character == '\0' || is_ecmascript_whitespace(character))
            }))
}

impl Validate for AiTarget {
    fn validate(&self) -> Validation {
        match self {
            AiTarget::Staged {} | AiTarget::Amend {} => Ok(()),
            AiTarget::Range { base, head, .. } => {
                check(is_revision(base), "base revision")?;
                check(is_revision(head), "head revision")
            }
        }
    }
}

/// `aiPreviewRequestSchema`. `id` is the open repository's ID; it also names the request for
/// cancellation.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiPreviewRequest {
    pub id: String,
    pub target: AiTarget,
}

impl Validate for AiPreviewRequest {
    fn validate(&self) -> Validation {
        request_id(&self.id)?;
        self.target.validate()
    }
}

/// Exactly what a provider would receive, for the user to approve (`aiPreviewSchema`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AiPreview {
    pub token: String,
    pub model: String,
    pub provider: AiProviderId,
    pub instructions: String,
    pub material: String,
    pub byte_length: usize,
    pub scope: String,
}

/// `aiSendSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiSend {
    pub id: String,
    pub token: String,
}

impl Validate for AiSend {
    fn validate(&self) -> Validation {
        request_id(&self.id)?;
        check(is_uuid(&self.token), "AI preview token")
    }
}

/// `aiCancelSchema`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiCancel {
    #[serde(default, deserialize_with = "strict::optional")]
    pub id: Option<String>,
}

impl Validate for AiCancel {
    fn validate(&self) -> Validation {
        self.id.as_deref().map_or(Ok(()), request_id)
    }
}
