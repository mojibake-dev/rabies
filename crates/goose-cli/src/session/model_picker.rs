//! rabies: `/model` with nothing after it, as in Claude Code: the models the session's
//! provider offers, in a list filtered as you type. The current model is the first row
//! and "Another provider…" the second, which lists the providers, asks for the key of one
//! that has none, the way `rabies configure` does, and lists that provider's models.
//! What is picked goes through `/model --provider <name> <model>`, which switches it.

use super::input::ModelCommandOptions;
use super::rabies_ui;
use anyhow::Result;
use goose::config::Config;
use goose::providers::base::Provider;
use goose::providers::inventory::default_inventory_configured;
use std::sync::Arc;

const ROWS: usize = 12;

#[derive(Clone, PartialEq, Eq)]
enum Row {
    Model(String),
    AnotherProvider,
}

/// The provider and model picked, or `None` when the list was left with Esc.
pub async fn pick(
    provider: Arc<dyn Provider>,
    provider_name: &str,
    current_model: &str,
) -> Result<Option<ModelCommandOptions>> {
    let session_provider = provider_name;
    let (mut provider, mut provider_name) = (provider, provider_name.to_string());
    loop {
        let models = models_of(provider.as_ref(), &provider_name).await;
        let current = (provider_name == session_provider).then_some(current_model);
        match pick_row(&provider_name, &models, current)? {
            None => return Ok(None),
            Some(Row::Model(model)) => {
                return Ok(Some(ModelCommandOptions {
                    provider: Some(provider_name),
                    model: Some(model),
                }))
            }
            Some(Row::AnotherProvider) => {
                let Some(name) = pick_provider(&provider_name).await? else {
                    return Ok(None);
                };
                if !keys_set(&name).await? {
                    return Ok(None);
                }
                provider = match goose::providers::create(&name, Vec::new()).await {
                    Ok(provider) => provider,
                    Err(e) => {
                        super::output::render_error(&format!("Cannot use '{name}': {e}"));
                        return Ok(None);
                    }
                };
                provider_name = name;
            }
        }
    }
}

/// The models `provider` offers an agent, asked of the provider as `rabies configure`
/// asks (those that can call tools, where the provider says), or its known ones when
/// it can't be asked.
async fn models_of(provider: &dyn Provider, name: &str) -> Vec<String> {
    let spinner = cliclack::spinner();
    spinner.start(format!("Asking {name} for its models"));
    let fetched = provider
        .fetch_recommended_models(goose::model_config::global_toolshim())
        .await;
    spinner.clear();
    match fetched {
        Ok(models) if !models.is_empty() => models,
        _ => goose::providers::get_from_registry(name)
            .await
            .map(|entry| {
                entry
                    .metadata()
                    .known_models
                    .iter()
                    .map(|model| model.name.clone())
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// The rows of the model list: the current model, "Another provider…", then the rest.
/// The list opens on its first row, which keeps cliclack's filter from scrolling the
/// matches out of view.
fn rows<'a>(models: &'a [String], current: Option<&'a str>) -> Vec<(Row, String, String)> {
    let mut rows: Vec<(Row, String, String)> = current
        .map(|model| {
            (
                Row::Model(model.to_string()),
                model.to_string(),
                "current".to_string(),
            )
        })
        .into_iter()
        .collect();
    rows.push((
        Row::AnotherProvider,
        "Another provider\u{2026}".to_string(),
        "asks for its key if it has none".to_string(),
    ));
    rows.extend(
        models
            .iter()
            .filter(|model| Some(model.as_str()) != current)
            .map(|model| (Row::Model(model.clone()), model.clone(), String::new())),
    );
    rows
}

fn pick_row(provider: &str, models: &[String], current: Option<&str>) -> Result<Option<Row>> {
    let title = format!("Which {provider} model? Type to filter");
    let picked = cliclack::select(title)
        .items(&rows(models, current))
        .filter_mode()
        .max_rows(ROWS)
        .interact();
    Ok(picked.ok())
}

/// The providers a session can switch to, by name, with whether each has its key.
async fn pick_provider(current: &str) -> Result<Option<String>> {
    let config = Config::global();
    let mut providers: Vec<_> = goose::providers::providers()
        .await
        .into_iter()
        .map(|(metadata, _)| metadata)
        .filter(|metadata| metadata.deprecated.is_none() && !metadata.name.ends_with("-acp"))
        .collect();
    providers.sort_by(|a, b| a.display_name.cmp(&b.display_name));
    // The current provider first, for the same reason as the current model.
    providers.sort_by_key(|metadata| metadata.name != current);
    let items: Vec<(String, String, String)> = providers
        .iter()
        .map(|metadata| {
            let state = if metadata.name == current {
                "current"
            } else if default_inventory_configured(&metadata.config_keys, config) {
                "key set"
            } else {
                "needs a key"
            };
            (
                metadata.name.clone(),
                metadata.display_name.clone(),
                state.to_string(),
            )
        })
        .collect();
    let picked = cliclack::select("Which provider? Type to filter")
        .items(&items)
        .filter_mode()
        .max_rows(ROWS)
        .interact();
    Ok(picked.ok())
}

/// Asks for each key `provider` needs and has none of, as `rabies configure` asks, and
/// keeps it where configure keeps it. False when one could not be kept or was refused.
async fn keys_set(provider: &str) -> Result<bool> {
    let config = Config::global();
    let entry = goose::providers::get_from_registry(provider).await?;
    let metadata = entry.metadata();
    let missing: Vec<_> = metadata
        .config_keys
        .iter()
        .filter(|key| !default_inventory_configured(std::slice::from_ref(*key), config))
        .collect();
    if missing.is_empty() {
        return Ok(true);
    }
    rabies_ui::notice(&format!(
        "{} needs {} before it can list its models",
        metadata.display_name,
        missing
            .iter()
            .map(|key| key.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    ));
    for key in missing {
        let kept = crate::commands::configure::configure_single_key(
            config,
            provider,
            &metadata.display_name,
            key,
        )
        .await;
        if !matches!(kept, Ok(true)) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_current_model_comes_first_then_another_provider_then_the_rest() {
        let models = vec!["a/one".to_string(), "b/two".to_string()];
        let labels = |current| {
            rows(&models, current)
                .into_iter()
                .map(|(_, label, hint)| format!("{label}|{hint}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            labels(Some("b/two")),
            [
                "b/two|current",
                "Another provider\u{2026}|asks for its key if it has none",
                "a/one|"
            ]
        );
        assert_eq!(
            labels(None)[0],
            "Another provider\u{2026}|asks for its key if it has none"
        );
        assert_eq!(labels(None).len(), 3);
    }
}
