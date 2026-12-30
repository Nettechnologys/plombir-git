//! Masking secrets in text published by an agent run (card_048494b497e6).
//!
//! Every text-publishing request authenticated with an agent run token runs
//! through this module so the bot's model key — both the value the container
//! was launched with (`pipeline_jobs.mask_secrets_encrypted`) and the bot
//! profile's current `model_key_encrypted` — as well as the attempt's run token
//! are masked with the exact same [`LogMask`](crate::auth::log_mask::LogMask)
//! used for job logs.
//!
//! Failure is closed: if either encrypted column cannot be read or decrypted,
//! or if a started job is missing its sealed mask snapshot, masking refuses
//! the write with [`SecretMaskUnavailable`] instead of publishing unmasked
//! text. A profile with no model key at all (`None`) adds nothing to the mask
//! and succeeds.

use anyhow::{Context, Result};
use sea_orm::DatabaseConnection;

use rg_db::ops::{agent_profile_ops, agent_run_ops, pipeline_ops};

use crate::auth::log_mask::LogMask;

/// The server could not load or decrypt the secret mask for an agent run, so
/// the write must be refused rather than published unmasked.
#[derive(Debug, thiserror::Error)]
#[error("{detail}")]
pub struct SecretMaskUnavailable {
    detail: String,
    #[source]
    source: Option<anyhow::Error>,
}

impl SecretMaskUnavailable {
    pub fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
            source: None,
        }
    }

    pub fn with_source(detail: impl Into<String>, source: anyhow::Error) -> Self {
        Self {
            detail: detail.into(),
            source: Some(source),
        }
    }
}

/// Collect every secret that must be masked in text published by `attempt_id`:
///
/// 1. the bot profile's current `model_key_encrypted`, if set;
/// 2. the sealed mask snapshot (`pipeline_jobs.mask_secrets_encrypted`) stored
///    when the run's job was handed out (which holds the model key the
///    container started with and the attempt's run token).
///
/// Returns `conflict` if the attempt or run no longer exists, and
/// [`SecretMaskUnavailable`] if either encrypted value fails to decrypt or a
/// started job has no sealed snapshot.
pub async fn secrets_for_attempt(
    db: &DatabaseConnection,
    encryption_key: &str,
    attempt_id: i64,
) -> Result<Vec<String>> {
    let Some((attempt, run)) = agent_run_ops::find_attempt_and_run(db, attempt_id).await? else {
        return Err(crate::error::conflict("this agent run has ended"));
    };
    if run.active != Some(true) || attempt.finished_at.is_some() {
        return Err(crate::error::conflict("this agent run has ended"));
    }

    let mut secrets = Vec::new();

    if let Some(sealed_model_key) = agent_profile_ops::find_by_bot(db, run.bot_id)
        .await
        .context("db: read bot profile for agent text masking")?
        .and_then(|profile| profile.model_key_encrypted)
    {
        let key = crate::auth::encryption::derive_key(encryption_key);
        let model_key = crate::auth::encryption::decrypt(&sealed_model_key, &key).map_err(|e| {
            SecretMaskUnavailable::with_source("unseal the bot profile's current model key", e)
        })?;
        secrets.push(model_key);
    }

    if let Some(pipeline_id) = attempt.pipeline_id {
        let jobs = pipeline_ops::list_jobs_by_pipeline_without_logs(db, pipeline_id)
            .await
            .context("db: read pipeline jobs for agent text masking")?;
        if jobs.is_empty() {
            if run.status != "queued" {
                return Err(SecretMaskUnavailable::new(
                    "the running agent run's pipeline has no job mask snapshot",
                )
                .into());
            }
        } else {
            for job in &jobs {
                match job.mask_secrets_encrypted.as_deref() {
                    Some(sealed) => {
                        let snapshot = super::job::open_mask_snapshot(sealed, encryption_key)
                            .map_err(|e| {
                                SecretMaskUnavailable::with_source(
                                    "unseal the agent job's secret mask snapshot",
                                    e,
                                )
                            })?;
                        secrets.extend(snapshot);
                    }
                    None if job.status != "pending" => {
                        return Err(SecretMaskUnavailable::new(
                            "the started agent job has no sealed secret mask snapshot",
                        )
                        .into());
                    }
                    None => {}
                }
            }
        }
    }

    Ok(secrets)
}

/// Build the shared [`LogMask`] used for both job logs and agent-published text.
pub fn build_mask(secrets: &[String]) -> LogMask {
    LogMask::new(secrets)
}

/// Mask `text` using the exact same [`LogMask`] implementation as job logs.
pub fn mask_text(text: &str, secrets: &[String]) -> String {
    crate::auth::encryption::mask_values(text, secrets)
}
