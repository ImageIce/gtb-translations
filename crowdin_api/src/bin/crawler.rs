use anyhow::{anyhow, bail, Context, Result};
use crowdin_api::analysis::generate::write_json_pretty;
use crowdin_api::analysis::types::OutputTranslation as PublishedTranslation;
use crowdin_api::common::{crowdin_api_dir, repo_root};
use futures::{stream, StreamExt, TryStreamExt};
use indexmap::IndexMap;
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::{header, Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::time::{sleep, Duration};

const CROWDIN_PHRASES_URL: &str = "https://crowdin.com/backend/phrases";
const CROWDIN_PHRASES_COUNT_URL: &str = "https://crowdin.com/backend/phrases/bilingual_count";
const CROWDIN_PHRASES_WITH_SUGGESTIONS_URL: &str =
    "https://crowdin.com/backend/phrases/phrases_with_suggestions";
const CROWDIN_MULTILINGUAL_URL: &str = "https://crowdin.com/backend/phrases/multilingual";
const CROWDIN_MULTILINGUAL_COUNT_URL: &str =
    "https://crowdin.com/backend/phrases/multilingual_count";
const CROWDIN_ALL_LANG_URL: &str = "https://crowdin.com/backend/suggestions/all_languages";
const DEFAULT_CONCURRENCY: usize = 32;
const MAX_CONCURRENCY: usize = 64;
const DEFAULT_MAX_RETRIES: usize = 6;
const DEFAULT_RETRY_BASE_MS: u64 = 1500;
const MAX_RETRY_DELAY_MS: u64 = 30_000;
const PAGE_PROGRESS_STEP: usize = 5;
const THEME_PROGRESS_STEP: usize = 100;

fn progress_bar(total: usize, template: &str) -> ProgressBar {
    let progress = if io::stderr().is_terminal() {
        ProgressBar::new(total as u64)
    } else {
        ProgressBar::hidden()
    };
    progress.set_style(
        ProgressStyle::with_template(template)
            .expect("valid progress template")
            .progress_chars("=> "),
    );
    progress
}

fn crawler_concurrency() -> usize {
    env::var("CROWDIN_MAX_CONCURRENCY")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|value| value.clamp(1, MAX_CONCURRENCY))
        .unwrap_or(DEFAULT_CONCURRENCY)
}

fn crawler_max_retries() -> usize {
    env::var("CROWDIN_MAX_RETRIES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_RETRIES)
}

fn crawler_retry_base_ms() -> u64 {
    env::var("CROWDIN_RETRY_BASE_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(DEFAULT_RETRY_BASE_MS)
}

fn retry_delay_ms(attempt: usize, retry_after_ms: Option<u64>) -> u64 {
    if let Some(delay_ms) = retry_after_ms {
        return delay_ms.min(MAX_RETRY_DELAY_MS);
    }
    let multiplier = 1_u64 << attempt.min(10);
    crawler_retry_base_ms()
        .saturating_mul(multiplier)
        .min(MAX_RETRY_DELAY_MS)
}

fn custom_filter_payload() -> String {
    // Keep this payload aligned with the request shape Crowdin accepts for bulk phrase queries.
    json!({
        "added_from": "",
        "added_to": "",
        "updated_from": "",
        "updated_to": "",
        "changed_from": "",
        "changed_to": "",
        "verbal_expression": "",
        "verbal_expression_scope": "translations",
        "translations": "",
        "duplicates": "",
        "tm_and_mt": "",
        "pre_translation": "",
        "approvals": "",
        "comments": "",
        "screenshots": "",
        "visibility": "",
        "qa_issues": "",
        "labels": [],
        "exclude_labels": [],
        "string_type": "",
        "votes": "",
        "votes_count": Value::Null,
        "translated_by_user": "",
        "not_translated_by_user": "",
        "approved_by_user": "",
        "not_approved_by_user": "",
        "approved_by_step": 0,
        "approved_step": 0,
        "sort_method": 0,
        "sort_ascending": 1,
        "em": 0,
        "croql_expression": "",
        "ai_query": ""
    })
    .to_string()
}

#[derive(Debug, Clone, Deserialize)]
struct Config {
    project_id: String,
    file_id: String,
    meta_language_id: String,
    target_languages: Vec<TargetLanguage>,
}

#[derive(Debug, Clone, Deserialize)]
struct TargetLanguage {
    id: String,
    code: String,
}

#[derive(Debug, Clone)]
struct Paths {
    env_file: PathBuf,
    config_file: PathBuf,
    output_file: PathBuf,
}

#[derive(Debug, Clone)]
struct Credentials {
    cookie: String,
    csrf_token: String,
}

#[derive(Debug, Clone)]
struct CrowdinCrawler {
    client: Client,
    creds: Arc<Credentials>,
    config: Arc<Config>,
    language_order: Arc<HashMap<String, usize>>,
}

#[derive(Debug, Clone)]
struct MetaItem {
    id: String,
    theme: String,
    source: Option<String>,
    is_duplicate: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
struct OutputTheme {
    id: Value,
    theme: String,
    #[serde(skip)]
    source: Option<String>,
    translations: Vec<OutputTranslation>,
}

#[derive(Debug, Serialize)]
struct StatsString {
    id: Value,
    file_id: String,
    key: String,
    source: String,
    translations: IndexMap<String, PublishedTranslation>,
}

// Crowdin file ID -> output name -> Crowdin string ID.
type StatsSelection = BTreeMap<String, BTreeMap<String, String>>;
type SharedByLanguage = HashMap<String, bool>;

#[derive(Debug, Clone, Serialize)]
struct OutputTranslation {
    id: Option<String>,
    text: Option<String>,
    language_id: Option<String>,
    is_approved: bool,
    is_shared: Option<bool>,
    approved_by: Option<String>,
    approved_at: Option<String>,
}

impl CrowdinCrawler {
    fn new(config: Arc<Config>, creds: Arc<Credentials>) -> Result<Self> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("failed to build HTTP client")?;
        let language_order = config
            .target_languages
            .iter()
            .enumerate()
            .map(|(index, language)| (language.id.clone(), index))
            .collect();

        Ok(Self {
            client,
            creds,
            config,
            language_order: Arc::new(language_order),
        })
    }

    fn request_headers(&self) -> Result<header::HeaderMap> {
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::USER_AGENT,
            header::HeaderValue::from_static(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/91.0.4472.124 Safari/537.36",
            ),
        );
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json, text/javascript, */*"),
        );
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        headers.insert(
            "x-csrf-token",
            header::HeaderValue::from_str(&self.creds.csrf_token)
                .context("invalid csrf token header value")?,
        );
        headers.insert(
            header::COOKIE,
            header::HeaderValue::from_str(&self.creds.cookie)
                .context("invalid cookie header value")?,
        );
        Ok(headers)
    }

    async fn post_form_text_with_retry(
        &self,
        url: &str,
        label: &str,
        payload: &[(String, String)],
    ) -> Result<String> {
        let max_retries = crawler_max_retries();

        for attempt in 0..=max_retries {
            let response = self
                .client
                .post(url)
                .headers(self.request_headers()?)
                .form(payload)
                .send()
                .await;

            match response {
                Ok(resp) => {
                    let status = resp.status();
                    let retry_after_ms = retry_after_ms(resp.headers());
                    let text = resp
                        .text()
                        .await
                        .with_context(|| format!("failed to read {} response body", label))?;

                    if status.is_success() {
                        return Ok(text);
                    }

                    if attempt < max_retries && should_retry_status(status) {
                        let delay_ms = retry_delay_ms(attempt, retry_after_ms);
                        eprintln!(
                            "crawler: retrying {} after status {} in {}ms ({}/{})",
                            label,
                            status,
                            delay_ms,
                            attempt + 1,
                            max_retries
                        );
                        sleep(Duration::from_millis(delay_ms)).await;
                        continue;
                    }

                    bail!("HTTP error {} from {} endpoint", status, label);
                }
                Err(err) => {
                    if attempt < max_retries {
                        let delay_ms = retry_delay_ms(attempt, None);
                        eprintln!(
                            "crawler: retrying {} after request error in {}ms ({}/{}): {}",
                            label,
                            delay_ms,
                            attempt + 1,
                            max_retries,
                            err
                        );
                        sleep(Duration::from_millis(delay_ms)).await;
                        continue;
                    }

                    return Err(err).with_context(|| format!("request to {} failed", label));
                }
            }
        }

        bail!("retry loop exhausted for {}", label)
    }

    async fn get_crowdin_phrase_data(
        &self,
        url: &str,
        file_id: &str,
        page: usize,
    ) -> Result<Value> {
        self.query_crowdin_phrases(url, file_id, page, &[], "")
            .await
    }

    async fn query_crowdin_phrases(
        &self,
        url: &str,
        file_id: &str,
        page: usize,
        languages: &[&str],
        query: &str,
    ) -> Result<Value> {
        let mut payload = vec![
            ("project_id".to_string(), self.config.project_id.clone()),
            ("file_id".to_string(), file_id.to_string()),
            ("page".to_string(), page.to_string()),
            ("filter".to_string(), "0".to_string()),
            ("custom_filter".to_string(), custom_filter_payload()),
            ("query".to_string(), query.to_string()),
            ("search_option".to_string(), "0".to_string()),
            ("case_sensitive".to_string(), "false".to_string()),
            ("search_full_match".to_string(), "false".to_string()),
            ("search_strict".to_string(), "false".to_string()),
            ("show_contextual_strings".to_string(), "false".to_string()),
        ];
        if languages.is_empty() {
            payload.push((
                "target_language_id".to_string(),
                self.config.meta_language_id.clone(),
            ));
        } else {
            payload.push(("workflow_step_id".to_string(), "0".to_string()));
            payload.extend(
                languages
                    .iter()
                    .map(|id| ("target_language_ids[]".to_string(), id.to_string())),
            );
        }
        let label = match url {
            CROWDIN_PHRASES_COUNT_URL | CROWDIN_MULTILINGUAL_COUNT_URL => {
                format!("phrase count for file {file_id}")
            }
            CROWDIN_PHRASES_WITH_SUGGESTIONS_URL => {
                payload.extend([
                    ("request".to_string(), "3".to_string()),
                    ("view_in_context".to_string(), "0".to_string()),
                    (
                        "multilingual_without_languages".to_string(),
                        "0".to_string(),
                    ),
                ]);
                format!("phrases with suggestions page {}", page)
            }
            _ => {
                payload.push(("request".to_string(), "1".to_string()));
                format!("phrases page {}", page)
            }
        };
        let text = self
            .post_form_text_with_retry(url, &label, &payload)
            .await?;

        let root: Value =
            serde_json::from_str(&text).context("failed to parse phrases endpoint JSON")?;

        if root.get("error").and_then(Value::as_bool).unwrap_or(false) {
            let msg = root
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("Unknown error");
            bail!("Crowdin phrases endpoint error: {}", msg);
        }

        let data = root
            .get("data")
            .cloned()
            .ok_or_else(|| anyhow!("No data found in phrases endpoint response"))?;

        Ok(data)
    }

    async fn get_shared_status(
        &self,
        file_id: &str,
        items: &[MetaItem],
        is_selection: bool,
    ) -> Result<HashMap<String, SharedByLanguage>> {
        let duplicates: HashSet<_> = items
            .iter()
            .filter(|item| item.is_duplicate != Some(false))
            .map(|item| item.id.as_str())
            .collect();
        if duplicates.is_empty() {
            return Ok(HashMap::new());
        }

        let languages: Vec<_> = self
            .config
            .target_languages
            .iter()
            .filter(|language| language.id != "-1")
            .map(|language| language.id.as_str())
            .collect();
        let requests = if is_selection {
            duplicates.iter().map(|id| (1, *id)).collect::<Vec<_>>()
        } else {
            let count = self
                .query_crowdin_phrases(CROWDIN_MULTILINGUAL_COUNT_URL, file_id, 1, &languages, "")
                .await?;
            let pages = extract_positive_usize(&count, "pages")
                .context("invalid multilingual page count")?;
            (1..=pages).map(|page| (page, "")).collect()
        };
        eprintln!("crawler: fetching shared translation status for file {file_id}");
        let languages = languages.as_slice();
        let duplicates = &duplicates;
        let batches: Vec<Vec<(String, SharedByLanguage)>> = stream::iter(requests)
            .map(|(page, query)| async move {
                let data = self
                    .query_crowdin_phrases(
                        CROWDIN_MULTILINGUAL_URL,
                        file_id,
                        page,
                        languages,
                        query,
                    )
                    .await?;
                let phrases = data["phrases"]
                    .as_array()
                    .context("missing multilingual phrases")?;
                let mut statuses = Vec::new();
                for entry in phrases {
                    let phrase = &entry["translation"];
                    let Some(id) = value_to_string_ref(&phrase["id"]) else {
                        continue;
                    };
                    if !duplicates.contains(id.as_str()) {
                        continue;
                    }
                    let Some(flags) = phrase["has_master_suggestions_per_language"].as_object()
                    else {
                        continue;
                    };
                    let values: SharedByLanguage = flags
                        .iter()
                        .filter_map(|(language, flag)| {
                            Some((language.clone(), flag["has_master_suggestions"].as_bool()?))
                        })
                        .collect();
                    statuses.push((id, values));
                }
                Ok::<_, anyhow::Error>(statuses)
            })
            .buffer_unordered(crawler_concurrency())
            .try_collect()
            .await?;
        Ok(batches.into_iter().flatten().collect())
    }

    async fn get_all_languages_for_translation(&self, translation_id: &str) -> Result<Vec<Value>> {
        let payload = vec![
            ("project_id".to_string(), self.config.project_id.clone()),
            ("translation_id".to_string(), translation_id.to_string()),
            ("plural_id".to_string(), "-1".to_string()),
            (
                "target_language_id".to_string(),
                self.config.meta_language_id.clone(),
            ),
        ];
        let label = format!("all_languages for id {}", translation_id);
        let text = self
            .post_form_text_with_retry(CROWDIN_ALL_LANG_URL, &label, &payload)
            .await?;

        let root: Value =
            serde_json::from_str(&text).context("failed to parse all_languages JSON")?;

        if root.get("error").and_then(Value::as_bool).unwrap_or(false) {
            let msg = root
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("Unknown error");
            bail!("Crowdin all_languages endpoint error: {}", msg);
        }

        let data_obj = root
            .get("data")
            .and_then(Value::as_object)
            .ok_or_else(|| anyhow!("Missing `data` object in all_languages response"))?;

        if !data_obj
            .get("success")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        {
            let msg = data_obj
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("Unknown error");
            bail!("Crowdin all_languages `data.success` error: {}", msg);
        }

        // Crowdin can split joined-language results into `assistance` and `other`.
        let assistance = data_obj
            .get("assistance")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let other = data_obj
            .get("other")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| anyhow!("Missing `data.other` array in all_languages response"))?;
        let mut deduped = HashMap::new();

        for item in assistance.into_iter().chain(other) {
            let Some(language_id) = item.get("language_id").and_then(value_to_string_ref) else {
                continue;
            };
            deduped.entry(language_id).or_insert(item);
        }

        let mut merged: Vec<Value> = deduped.into_values().collect();
        // Preserve the configured target language order so downstream JSON stays diff-stable.
        merged.sort_by_key(|item| {
            item.get("language_id")
                .and_then(value_to_string_ref)
                .and_then(|language_id| self.language_order.get(&language_id).copied())
                .unwrap_or(self.language_order.len())
        });

        Ok(merged)
    }

    async fn crawl(
        &self,
        file_id: &str,
        selection: Option<&HashSet<&str>>,
    ) -> Result<Vec<OutputTheme>> {
        let started_at = Instant::now();
        let interactive = io::stderr().is_terminal();
        let concurrency = crawler_concurrency();
        let count = self
            .get_crowdin_phrase_data(CROWDIN_PHRASES_COUNT_URL, file_id, 1)
            .await?;
        let total_pages = extract_positive_usize(&count, "pages")
            .context("invalid `pages` in phrase count response")?;
        extract_positive_usize(&count, "found")
            .context("invalid `found` in phrase count response")?;
        let first_page = self
            .get_crowdin_phrase_data(CROWDIN_PHRASES_URL, file_id, 1)
            .await?;
        // The editor's detailed listing includes approval timestamps for the meta language.
        // The count comes from a separate endpoint even when the detailed listing is available.
        let detailed_page = self
            .get_crowdin_phrase_data(CROWDIN_PHRASES_WITH_SUGGESTIONS_URL, file_id, 1)
            .await
            .ok()
            .filter(|data| matches_phrase_page(&first_page, data));
        let (phrases_url, first_page) = match detailed_page {
            Some(data) => (CROWDIN_PHRASES_WITH_SUGGESTIONS_URL, data),
            None => (CROWDIN_PHRASES_URL, first_page),
        };
        eprintln!("crawler: using phrase listing at {phrases_url} for file {file_id}");

        let mut meta_items = Vec::new();
        let mut meta_translations: HashMap<String, OutputTranslation> = HashMap::new();

        parse_page_phrases(
            &first_page,
            &self.config.meta_language_id,
            selection,
            &mut meta_items,
            &mut meta_translations,
        )
        .context("failed to parse first page phrases")?;

        let page_bar = progress_bar(
            total_pages,
            "pages  [{bar:32.cyan/blue}] {pos:>3}/{len:3} {elapsed_precise}",
        );
        page_bar.set_position(1);
        if !interactive {
            eprintln!("crawler: using concurrency {concurrency}");
            eprintln!("crawler: fetched phrase pages 1/{total_pages}");
        }

        if total_pages > 1 {
            let pages: Vec<usize> = (2..=total_pages).collect();
            let page_progress = Arc::new(AtomicUsize::new(1));
            let page_bar = page_bar.clone();
            let page_results: Vec<(usize, Value)> = stream::iter(pages)
                .map(|page| {
                    let crawler = self.clone();
                    let page_progress = page_progress.clone();
                    let page_bar = page_bar.clone();
                    async move {
                        let data = crawler
                            .get_crowdin_phrase_data(phrases_url, file_id, page)
                            .await?;
                        let done = page_progress.fetch_add(1, Ordering::Relaxed) + 1;
                        if interactive {
                            page_bar.set_position(done as u64);
                        } else if should_log_progress(done, total_pages, PAGE_PROGRESS_STEP) {
                            eprintln!("crawler: fetched phrase pages {done}/{total_pages}");
                        }
                        Ok::<(usize, Value), anyhow::Error>((page, data))
                    }
                })
                .buffer_unordered(concurrency)
                .try_collect()
                .await?;

            let mut page_results = page_results;
            page_results.sort_by_key(|(page, _)| *page);
            for (page, data) in page_results {
                parse_page_phrases(
                    &data,
                    &self.config.meta_language_id,
                    selection,
                    &mut meta_items,
                    &mut meta_translations,
                )
                .with_context(|| format!("failed to parse phrases page {}", page))?;
            }
        }
        if interactive {
            page_bar.finish_with_message(format!("pages  done ({total_pages} pages)"));
        }

        if let Some(selection) = selection {
            let missing: Vec<_> = selection
                .iter()
                .filter(|id| !meta_translations.contains_key(**id))
                .copied()
                .collect();
            if !missing.is_empty() {
                bail!(
                    "Crowdin file {file_id} is missing configured strings: {}",
                    missing.join(", ")
                );
            }
        }

        let shared = Arc::new(
            self.get_shared_status(file_id, &meta_items, selection.is_some())
                .await?,
        );
        let items = Arc::new(meta_items);
        let meta_map = Arc::new(meta_translations);
        let theme_total = items.len();
        let kind = if selection.is_some() {
            "stats strings"
        } else {
            "themes"
        };
        let theme_progress = Arc::new(AtomicUsize::new(0));
        let theme_bar = progress_bar(
            theme_total,
            "themes [{bar:32.green/blue}] {pos:>4}/{len:4} {elapsed_precise}",
        );

        if !interactive {
            eprintln!("crawler: fetching translations for {theme_total} {kind}");
        }

        let crawled: Vec<OutputTheme> = stream::iter(items.iter().cloned())
            .map(|item| {
                let crawler = self.clone();
                let meta_map = meta_map.clone();
                let shared = shared.clone();
                let theme_progress = theme_progress.clone();
                let theme_bar = theme_bar.clone();
                async move {
                    let meta_translation = meta_map.get(&item.id).cloned().ok_or_else(|| {
                        anyhow!("missing meta translation for item id {}", item.id)
                    })?;
                    let others = crawler
                        .get_all_languages_for_translation(&item.id)
                        .await
                        .with_context(|| format!("failed all_languages for id {}", item.id))?;
                    let shared = shared.get(&item.id);
                    let output = build_output_theme(
                        item,
                        meta_translation,
                        others,
                        crawler.language_order.as_ref(),
                        shared,
                    )?;
                    let done = theme_progress.fetch_add(1, Ordering::Relaxed) + 1;
                    if interactive {
                        theme_bar.set_position(done as u64);
                    } else if should_log_progress(done, theme_total, THEME_PROGRESS_STEP) {
                        eprintln!("crawler: fetched {kind} translations {done}/{theme_total}");
                    }
                    Ok::<OutputTheme, anyhow::Error>(output)
                }
            })
            .buffer_unordered(concurrency)
            .try_collect()
            .await?;
        if interactive {
            theme_bar.finish_with_message(format!(
                "{kind} done ({} entries, {:.1}s)",
                crawled.len(),
                started_at.elapsed().as_secs_f32()
            ));
        }
        eprintln!(
            "crawler: completed {} {kind} in {:.1}s",
            crawled.len(),
            started_at.elapsed().as_secs_f32()
        );
        Ok(crawled)
    }

    async fn crawl_stats(
        &self,
        selection: StatsSelection,
    ) -> Result<BTreeMap<String, StatsString>> {
        let languages: HashMap<_, _> = self
            .config
            .target_languages
            .iter()
            .filter(|language| language.id != "-1")
            .map(|language| {
                let code = match language.id.as_str() {
                    "109" => "pirate",
                    "63" => "pt_br",
                    _ => language.code.as_str(),
                };
                (language.id.as_str(), code)
            })
            .collect();
        let mut output = BTreeMap::new();
        for (file_id, names) in selection {
            let ids: HashSet<_> = names.values().map(String::as_str).collect();
            if ids.is_empty() || ids.len() != names.len() {
                bail!("Crowdin file {file_id} requires distinct, nonempty stats string selections");
            }
            let mut phrases: HashMap<_, _> = self
                .crawl(&file_id, Some(&ids))
                .await?
                .into_iter()
                .map(|phrase| (phrase.id.to_string(), phrase))
                .collect();
            for (name, id) in names {
                let phrase = phrases
                    .remove(&id)
                    .with_context(|| format!("missing stats string {name} ({file_id}/{id})"))?;
                let source = phrase
                    .source
                    .filter(|text| !text.is_empty())
                    .with_context(|| {
                        format!("missing source text for stats string {name} ({file_id}/{id})")
                    })?;
                let translations = phrase
                    .translations
                    .into_iter()
                    .filter_map(|entry| {
                        let code = languages.get(entry.language_id.as_deref()?)?;
                        let text = entry.text.filter(|text| !text.is_empty())?;
                        Some((
                            (*code).to_string(),
                            PublishedTranslation {
                                translation: Some(text),
                                is_approved: entry.is_approved,
                                is_shared: entry.is_shared,
                                approved_at: entry.approved_at,
                            },
                        ))
                    })
                    .collect();
                let string = StatsString {
                    id: phrase.id,
                    file_id: file_id.clone(),
                    key: phrase.theme,
                    source,
                    translations,
                };
                if output.insert(name.clone(), string).is_some() {
                    bail!("duplicate stats string name {name}");
                }
            }
        }
        if output.is_empty() {
            bail!("stats string selection is empty");
        }
        Ok(output)
    }
}

fn should_retry_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

fn retry_after_ms(headers: &header::HeaderMap) -> Option<u64> {
    headers
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .map(|seconds| seconds.saturating_mul(1000))
}

fn should_log_progress(done: usize, total: usize, step: usize) -> bool {
    done == 1 || done == total || done.is_multiple_of(step)
}

fn matches_phrase_page(flat: &Value, detailed: &Value) -> bool {
    let (Some(flat), Some(detailed)) = (flat["phrases"].as_array(), detailed["phrases"].as_array())
    else {
        return false;
    };
    !detailed.is_empty()
        && detailed.len() == flat.len()
        && flat.iter().zip(detailed).all(|(flat, detailed)| {
            value_to_string_ref(&flat["id"]) == value_to_string_ref(&detailed["translation"]["id"])
        })
        && detailed
            .iter()
            .any(|phrase| phrase["suggestions"].is_array())
}

fn parse_page_phrases(
    page_data: &Value,
    meta_language_id: &str,
    selection: Option<&HashSet<&str>>,
    meta_items: &mut Vec<MetaItem>,
    meta_translations: &mut HashMap<String, OutputTranslation>,
) -> Result<()> {
    let phrases = page_data
        .get("phrases")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("missing `phrases` array"))?;

    for phrase in phrases {
        let translation = phrase
            .get("translation")
            .filter(|value| value.is_object())
            .unwrap_or(phrase);

        let id_value = translation
            .get("id")
            .ok_or_else(|| anyhow!("translation missing `id`"))?
            .clone();
        let id = value_to_string(&id_value).ok_or_else(|| anyhow!("invalid translation id"))?;
        if selection.is_some_and(|ids| !ids.contains(id.as_str())) {
            continue;
        }
        let theme = translation
            .get("key")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("translation missing `key`"))?
            .to_string();
        let is_duplicate = value_to_string_ref(&translation["duplicate_of"])
            .and_then(|id| id.parse::<u64>().ok())
            .map(|id| id != 0);

        meta_items.push(MetaItem {
            id: id.clone(),
            theme,
            is_duplicate,
            source: translation
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_string),
        });

        let suggestion = phrase
            .get("suggestions")
            .and_then(Value::as_array)
            .and_then(|suggestions| suggestions.first());
        let validation = suggestion
            .and_then(|suggestion| suggestion.get("validations"))
            .and_then(|validations| validations.get("2"));
        let phrase_approved = phrase.get("is_fully_approved").and_then(Value::as_u64) == Some(1);

        let item = OutputTranslation {
            id: suggestion
                .and_then(|suggestion| suggestion.get("id"))
                .and_then(value_to_string_ref),
            text: suggestion
                .and_then(|suggestion| suggestion.get("text"))
                .and_then(value_to_string_ref)
                .or_else(|| {
                    phrase
                        .get("top_suggestion_text")
                        .and_then(value_to_string_ref)
                }),
            language_id: Some(meta_language_id.to_string()),
            is_approved: validation
                .and_then(|validation| validation.get("approved"))
                .and_then(Value::as_bool)
                .unwrap_or(phrase_approved),
            is_shared: (is_duplicate == Some(true))
                .then(|| translation["has_master_suggestions"].as_bool())
                .flatten(),
            approved_by: validation
                .and_then(|validation| validation.get("approved_by"))
                .and_then(value_to_string_ref),
            approved_at: validation
                .and_then(|validation| validation.get("approved_date_iso"))
                .and_then(value_to_string_ref),
        };

        meta_translations.insert(id, item);
    }

    Ok(())
}

fn build_output_theme(
    item: MetaItem,
    meta_translation: OutputTranslation,
    others: Vec<Value>,
    language_order: &HashMap<String, usize>,
    shared: Option<&SharedByLanguage>,
) -> Result<OutputTheme> {
    let mut translations = Vec::with_capacity(others.len() + 1);
    // The phrases endpoint only gives the meta language suggestion for the current context.
    translations.push(meta_translation);

    for other in others {
        let approved = other
            .get("validations")
            .and_then(|v| v.get("2"))
            .cloned()
            .unwrap_or(Value::Object(Default::default()));

        translations.push(OutputTranslation {
            id: other.get("id").and_then(value_to_string_ref),
            text: other.get("text").and_then(value_to_string_ref),
            language_id: other.get("language_id").and_then(value_to_string_ref),
            is_approved: approved
                .get("approved")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            is_shared: None,
            approved_by: approved.get("approved_by").and_then(value_to_string_ref),
            approved_at: approved
                .get("approved_date_iso")
                .and_then(value_to_string_ref),
        });
    }
    for translation in &mut translations {
        translation.is_shared = match (translation.text.as_deref(), item.is_duplicate) {
            (None | Some(""), _) => None,
            (_, Some(false)) => Some(false),
            _ => translation
                .language_id
                .as_deref()
                .and_then(|language| shared?.get(language).copied())
                .or(translation.is_shared),
        };
    }
    translations.sort_by_key(|translation| {
        translation
            .language_id
            .as_ref()
            .and_then(|language_id| language_order.get(language_id).copied())
            .unwrap_or(language_order.len())
    });

    Ok(OutputTheme {
        id: parse_id_value(&item.id),
        theme: item.theme,
        source: item.source,
        translations,
    })
}

fn parse_id_value(s: &str) -> Value {
    if let Ok(n) = s.parse::<u64>() {
        Value::Number(n.into())
    } else if let Ok(n) = s.parse::<i64>() {
        Value::Number(n.into())
    } else {
        Value::String(s.to_string())
    }
}

fn value_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null => None,
        _ => Some(v.to_string()),
    }
}

fn value_to_string_ref(v: &Value) -> Option<String> {
    value_to_string(v)
}

fn extract_positive_usize(v: &Value, key: &str) -> Result<usize> {
    let n = v
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("missing `{}` as u64", key))?;
    if n == 0 {
        bail!("`{}` must be > 0", key);
    }
    Ok(n as usize)
}

fn read_json_file<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("failed to parse JSON {}", path.display()))
}

fn parse_meta_language_id(raw: &str) -> String {
    if let Some(start) = raw.rfind('(') {
        if let Some(end) = raw.rfind(')') {
            if start < end {
                return raw[start + 1..end].to_string();
            }
        }
    }
    raw.to_string()
}

fn resolve_paths() -> Result<Paths> {
    let crowdin_api_dir = crowdin_api_dir()?;
    Ok(Paths {
        env_file: crowdin_api_dir.join(".env"),
        config_file: crowdin_api_dir.join("conf").join("config.json"),
        output_file: crowdin_api_dir.join("result").join("source.json"),
    })
}

fn load_credentials(env_file: &Path) -> Result<Credentials> {
    if env_file.exists() {
        let _ = dotenvy::from_path(env_file);
    } else {
        let _ = dotenvy::dotenv();
    }

    let cookie = env::var("CROWDIN_COOKIE")
        .context("missing CROWDIN_COOKIE (run credentials first or set env manually)")?;
    let csrf_token = env::var("CROWDIN_CSRF_TOKEN")
        .context("missing CROWDIN_CSRF_TOKEN (run credentials first or set env manually)")?;

    Ok(Credentials { cookie, csrf_token })
}

fn write_output(path: &Path, data: &[OutputTheme]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create output dir {}", parent.display()))?;
    }

    let file =
        fs::File::create(path).with_context(|| format!("failed to create {}", path.display()))?;
    serde_json::to_writer_pretty(file, data)
        .with_context(|| format!("failed to write JSON {}", path.display()))?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let stats = match args.as_slice() {
        [] => false,
        [arg] if arg == "--stats" => true,
        _ => bail!("usage: crawler [--stats]"),
    };
    let paths = resolve_paths()?;
    let mut config: Config = read_json_file(&paths.config_file)?;
    config.meta_language_id =
        parse_meta_language_id(&env::var("META_LANGUAGE_ID").unwrap_or(config.meta_language_id));
    let creds = load_credentials(&paths.env_file)?;

    let crawler = CrowdinCrawler::new(Arc::new(config), Arc::new(creds))?;
    if stats {
        let selection = read_json_file(&crowdin_api_dir()?.join("conf/stats-strings.json"))?;
        let data = crawler.crawl_stats(selection).await?;
        write_json_pretty(
            &repo_root()?.join("lib/source/stats-translations.json"),
            &data,
        )?;
    } else {
        let data = crawler.crawl(&crawler.config.file_id, None).await?;
        write_output(&paths.output_file, &data)?;
    }
    Ok(())
}
