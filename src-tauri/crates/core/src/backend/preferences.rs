//! The productivity preferences: application-wide choices about how Git work is carried out.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::{Error, ErrorCode, Result};
use crate::ipc::validate::{check, Validate, Validation};
use crate::storage::JsonFile;
use crate::stores::support::{integral_numbers, MAX_SAFE_INTEGER};

/// `productivityPreferencesSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProductivityPreferences {
    pub version: u32,
    /// Changes with every save, so a Preferences window that shows older values cannot overwrite
    /// newer ones.
    pub revision: u64,
    pub fetch_all_tags: bool,
    /// Operations list every Git command they ran in front of their output.
    pub verbose_git_output: bool,
    #[serde(default)]
    pub update_submodules_on_checkout: bool,
}

impl Default for ProductivityPreferences {
    fn default() -> Self {
        Self {
            version: 1,
            revision: 0,
            fetch_all_tags: true,
            verbose_git_output: false,
            update_submodules_on_checkout: false,
        }
    }
}

impl Validate for ProductivityPreferences {
    fn validate(&self) -> Validation {
        check(self.version == 1, "productivity preferences version")?;
        check(self.revision <= MAX_SAFE_INTEGER, "productivity preferences revision")
    }
}

/// The saved preferences. A document that cannot be understood is set aside and the defaults
/// apply.
pub struct ProductivityStore {
    file: JsonFile<ProductivityPreferences>,
}

impl ProductivityStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let file = JsonFile::new(path, ProductivityPreferences::default)
            .with_migration(integral_numbers)
            .with_validation(|value: &ProductivityPreferences| {
                value.validate().map_err(|invalid| invalid.0.to_owned())
            });
        Self { file }
    }

    pub async fn read(&self) -> Result<ProductivityPreferences> {
        self.file.read().await
    }

    /// Replaces the preferences with `request` and advances the revision. `request.revision` must
    /// be the saved one.
    pub async fn save(&self, request: ProductivityPreferences) -> Result<ProductivityPreferences> {
        self.file
            .update(|value| {
                if value.revision != request.revision {
                    return Err(Error::expected(
                        ErrorCode::StaleSnapshot,
                        "Preferences changed in another window. Reopen Preferences and try again.",
                    ));
                }
                let revision = value.revision + 1;
                *value = ProductivityPreferences { revision, ..request };
                Ok(())
            })
            .await?;
        self.file.read().await
    }
}
