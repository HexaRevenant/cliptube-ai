use arboard::Clipboard;

use super::*;
use crate::ai::{
    self, AiProvider, OPENCODE_DEFAULT_CHAT_URL, OPENCODE_DEFAULT_MODELS_URL, SummaryService,
};
use crate::db::{self, VideoEntry};
use crate::history;
use crate::share_link::ShareLinkService;
use tracing::{error, info, warn};

impl YoutubeNativeApp {
    fn persist_transcript_failure(&mut self, video_id: &str, error: &str) {
        self.bucket_transcript_failure(video_id, error);

        let Some(conn) = self.db_conn.as_ref() else {
            warn!(
                "No se pudo persistir el error de transcript para {}: DB no disponible | {}",
                video_id, error
            );
            return;
        };

        let category = Self::classify_transcript_error(error);
        info!(
            "[TRANSCRIPT-FAIL] Persisting transcript failure | video_id={} category={} error={}",
            video_id, category, error
        );
        if let Err(e) = db::update_transcript_failure(conn, video_id, category, error) {
            error!(
                "Falló persistir error de transcript: video_id={} category={} db_error={} original_error={}",
                video_id, category, e, error
            );
        } else {
            info!(
                "[TRANSCRIPT-FAIL] Persisted OK | video_id={} category={}",
                video_id, category
            );
            self.invalidate_dashboard_counts();
        }
    }

    fn clear_transcript_failure_buckets(&mut self) {
        self.transcript_fail_no_subs.clear();
        self.transcript_fail_age_restricted.clear();
        self.transcript_fail_antibot.clear();
        self.transcript_fail_other.clear();
    }

    fn push_unique(bucket: &mut Vec<String>, value: String) {
        if !bucket.iter().any(|v| v == &value) {
            bucket.push(value);
        }
    }

    fn bucket_transcript_failure(&mut self, video_id: &str, error: &str) {
        let msg = format!("{video_id} | {error}");
        let category = Self::classify_transcript_error(error);
        if category == "no_subtitles" {
            Self::push_unique(&mut self.transcript_fail_no_subs, msg);
        } else if category == "age_restricted" {
            Self::push_unique(&mut self.transcript_fail_age_restricted, msg);
        } else if category == "antibot_or_block" {
            Self::push_unique(&mut self.transcript_fail_antibot, msg);
        } else {
            Self::push_unique(&mut self.transcript_fail_other, msg);
        }
    }

    fn classify_transcript_error(error: &str) -> &'static str {
        let low = error.to_lowercase();
        if low.contains("subtítulos están deshabilitados")
            || low.contains("subtitulos estan deshabilitados")
            || low.contains("subtitles are disabled")
            || low.contains("subtitles disabled")
            || low.contains("transcripts disabled")
            || low.contains("captions are disabled")
            || low.contains("caption disabled")
            || low.contains("no tiene subtítulos")
            || low.contains("no tiene subtitulos")
            || low.contains("no subtitles available")
            || low.contains("subtitle not available")
            || low.contains("no transcript")
        {
            "no_subtitles"
        } else if low.contains("inappropriate")
            || low.contains("age")
            || low.contains("sign in to confirm your age")
        {
            "age_restricted"
        } else if low.contains("anti-bot")
            || low.contains("forbidden")
            || low.contains("unauthorized")
            || low.contains("429")
            || low.contains("rate limit")
        {
            "antibot_or_block"
        } else {
            "other"
        }
    }

    pub(super) fn refresh_history_page(&mut self) {
        let Some(conn) = self.db_conn.as_ref() else {
            self.history_entries.clear();
            self.history_total = 0;
            self.history_page = 0;
            return;
        };
        self.history_total = db::count_videos(conn).map(|v| v as usize).unwrap_or(0);
        let max_page = self.history_total.saturating_sub(1) / super::HISTORY_UI_LIMIT;
        if self.history_page > max_page {
            self.history_page = max_page;
        }
        let offset = self.history_page * super::HISTORY_UI_LIMIT;
        self.history_entries =
            db::load_videos_page(conn, offset, super::HISTORY_UI_LIMIT).unwrap_or_default();
        self.transcript_error_entries =
            db::load_videos_with_transcript_errors_limited(conn, 10).unwrap_or_default();
    }

    pub(super) fn history_prev_page(&mut self) {
        if self.history_page > 0 {
            self.history_page -= 1;
            self.refresh_history_page();
        }
    }

    pub(super) fn history_next_page(&mut self) {
        let max_page = self.history_total.saturating_sub(1) / super::HISTORY_UI_LIMIT;
        if self.history_page < max_page {
            self.history_page += 1;
            self.refresh_history_page();
        }
    }

    pub(super) fn invalidate_dashboard_counts(&mut self) {
        self.dashboard_last_refresh = None;
    }

    pub(super) fn maybe_refresh_dashboard_counts_async(&mut self) {
        if self.dashboard_refresh_in_flight {
            return;
        }
        if let Some(last) = self.dashboard_last_refresh
            && last.elapsed() < super::DASHBOARD_REFRESH_INTERVAL
        {
            return;
        }
        self.dashboard_refresh_in_flight = true;
        let tx = self.tx.clone();
        let background_db = self.state.background_db.clone();
        self.runtime.spawn(async move {
            // Sync queries only, never await while holding the lock. Any lock or
            // query failure sends None so the handler keeps previous counts.
            let counts = (|| -> Option<super::DashboardCounts> {
                let guard = background_db.lock().ok()?;
                let conn = guard.as_ref()?;
                Some(super::DashboardCounts {
                    pending: db::count_pending_summaries(conn).ok().map(|v| v as usize)?,
                    retryable: db::count_retryable_summaries(conn)
                        .ok()
                        .map(|v| v as usize)?,
                    missing_segments: db::count_videos_without_segments(conn)
                        .ok()
                        .map(|v| v as usize)?,
                    retryable_with_transcript: db::count_retryable_summaries_with_transcript(conn)
                        .ok()
                        .map(|v| v as usize)?,
                    missing_transcripts: db::count_missing_transcripts(conn)
                        .ok()
                        .map(|v| v as usize)?,
                    transcript_errors: db::count_transcript_errors(conn)
                        .ok()
                        .map(|v| v as usize)?,
                })
            })();
            let _ = tx.send(BackgroundMessage::DashboardCountsUpdated { counts });
        });
    }

    pub(super) fn switch_ui_language(&mut self, new_language: UiLanguage) {
        if self.ui_language == new_language {
            return;
        }

        let previous = self.ui_language;
        self.ui_language = new_language;
        self.languages = new_language.prefers_transcript_languages().into();

        if self.status_text == previous.text("status_init")
            || self.status_text == previous.text("status_context_ready")
            || self.status_text == previous.text("status_improved")
            || self.status_text == previous.text("status_chat_ready")
        {
            self.status_text = new_language.text("status_init").into();
        }

        if let Some(first) = self.chat_messages.first_mut()
            && matches!(first.role, ChatRole::Assistant)
            && (first.content == previous.text("chat_initial")
                || first.content == previous.text("status_context_ready"))
        {
            first.content = new_language.text("chat_initial").into();
        }
    }

    pub(super) fn effective_ollama_base_url(&self) -> Result<String, String> {
        ollama_base_url(
            &self.ollama_host,
            &self.ollama_port,
            &self.ollama_endpoint_override,
            self.ui_language.text("status_invalid_connection"),
        )
    }

    /// Plain values the service mapping needs, borrowed from the app state.
    fn ai_service_input(&self) -> AiServiceInput<'_> {
        AiServiceInput {
            provider: self.ai_provider,
            ollama_host: &self.ollama_host,
            ollama_port: &self.ollama_port,
            ollama_endpoint_override: &self.ollama_endpoint_override,
            opencode_chat_url: &self.opencode_chat_url,
            opencode_models_url: &self.opencode_models_url,
            opencode_api_key: &self.opencode_api_key,
            active_model: self.active_model(),
            invalid_connection_message: self.ui_language.text("status_invalid_connection"),
        }
    }

    fn summary_service_for_current_settings(&self) -> Result<SummaryService, String> {
        summary_service_for_settings(&self.state.summary_service, &self.ai_service_input())
    }

    /// Endpoint shown next to the model count for the active provider.
    fn provider_endpoint_label(&self) -> String {
        match self.ai_provider {
            AiProvider::Ollama => self.effective_ollama_base_url().unwrap_or_default(),
            AiProvider::OpenCode => {
                non_empty_or(&self.opencode_models_url, OPENCODE_DEFAULT_MODELS_URL)
            }
        }
    }

    /// Switch backend, drop the previous provider's models and reload the new
    /// provider's list. Any analysis already running keeps its own service.
    pub(super) fn switch_ai_provider(&mut self, provider: AiProvider) {
        if self.ai_provider == provider {
            return;
        }
        self.ai_provider = provider;
        self.model_options =
            initial_model_options(provider, &self.model_name, &self.opencode_model);
        info!("ai provider switched: provider={}", provider.as_str());
        self.refresh_models();
    }

    pub(super) fn proxy_active(&self) -> bool {
        if !self.proxy_enabled {
            return false;
        }
        self.state
            .proxy_manager
            .read()
            .ok()
            .map(|pm| pm.is_enabled())
            .unwrap_or(false)
    }

    pub(super) fn toggle_proxy_enabled(&mut self, enabled: bool) {
        if self.proxy_enabled == enabled {
            return;
        }
        self.proxy_enabled = enabled;
        if let Ok(pm) = self.state.proxy_manager.write() {
            pm.set_enabled(enabled);
        }
        info!("Proxy toggle: enabled={}", enabled);
    }

    pub(super) fn sync_proxy_url(&mut self) {
        let url = self.proxy_url.trim().to_string();
        if url.is_empty() {
            return;
        }
        if let Ok(pm) = self.state.proxy_manager.write() {
            pm.set_proxy_url(&url);
        }
        info!("Proxy URL sincronizada: {}", url);
    }

    pub(super) fn persisted_settings(&self) -> PersistedUiSettings {
        let current = self.ai_settings_snapshot();
        let ai = persisted_ai_fields(&current, &self.ai_baseline, &self.ai_persisted);

        PersistedUiSettings {
            ui_language: self.ui_language.code().to_string(),
            languages: self.languages.clone(),
            model_name: self.model_name.clone(),
            output_style_index: self.output_style_index,
            ollama_host: self.ollama_host.clone(),
            ollama_port: self.ollama_port.clone(),
            ollama_endpoint_override: self.ollama_endpoint_override.clone(),
            proxy_enabled: self.proxy_enabled,
            proxy_url: self.proxy_url.clone(),
            ai_provider: ai.provider,
            opencode_chat_url: ai.opencode_chat_url,
            opencode_models_url: ai.opencode_models_url,
            opencode_model: ai.opencode_model,
            opencode_api_key: ai.opencode_api_key,
        }
    }

    /// The AI settings the app is using right now, in the same shape startup
    /// resolution produces, so persistence can compare against the baseline.
    fn ai_settings_snapshot(&self) -> ResolvedAiSettings {
        ResolvedAiSettings {
            provider: self.ai_provider,
            opencode_chat_url: self.opencode_chat_url.clone(),
            opencode_models_url: self.opencode_models_url.clone(),
            opencode_model: self.opencode_model.clone(),
            opencode_api_key: self.opencode_api_key.clone(),
        }
    }

    /// Clears the 9 result fields plus segments. Only a NEW analysis (or an
    /// explicit user action) wipes results — background errors must preserve them.
    fn clear_analysis_results(&mut self) {
        self.source_url.clear();
        self.video_meta.clear();
        self.summary.clear();
        self.key_points_text.clear();
        self.share_text.clear();
        self.latest_share_link.clear();
        self.share_link_token_input.clear();
        self.share_link_resolved_text.clear();
        self.transcript_text.clear();
        self.segments.clear();
    }

    pub(super) fn start_analysis(&mut self) {
        if self.busy {
            info!("start_analysis ignored: busy=true");
            return;
        }

        if self.auto_processing || self.importing_history {
            info!(
                "start_analysis ignored: auto_processing={} importing_history={}",
                self.auto_processing, self.importing_history
            );
            self.status_text = "⏳ Esperá a que termine el procesamiento automático".into();
            return;
        }

        let url = self.url.trim().to_string();
        if url.is_empty() {
            self.status_text = self.ui_language.text("status_need_url").into();
            warn!("start_analysis aborted: empty url");
            return;
        }

        // Check if already analyzed in database (unless forcing re-analysis)
        if !self.force_reanalyze
            && let Ok(video_id) = crate::transcript_helpers::extract_video_id(&url)
            && let Some(conn) = self.db_conn.as_mut()
            && let Ok(Some(entry)) = db::load_video_by_id(conn, &video_id)
            && !entry.summary.is_empty()
        {
            info!("start_analysis cache hit: video_id={video_id}");
            self.load_video_from_db(&entry);
            self.status_text = self.ui_language.text("status_loaded_from_history").into();
            return;
        }

        // New analysis clears previous results (spec: fields clear only on new analysis)
        self.clear_analysis_results();
        self.busy = true;
        self.status_text = self.ui_language.text("status_fetching").into();
        info!(
            "start_analysis queued: url={} languages={} output_style_index={} provider={} model={}",
            url,
            self.languages,
            self.output_style_index,
            self.ai_provider.as_str(),
            self.active_model()
        );

        let state = self.state.clone();
        let tx = self.tx.clone();
        let languages = parse_languages(&self.languages);
        let output_style_index = self.output_style_index;
        let output_style = parse_output_style_index(output_style_index);
        let ui_language = self.ui_language;
        let summary_service = match self.summary_service_for_current_settings() {
            Ok(service) => service,
            Err(error) => {
                warn!(
                    "Configuración de IA inválida para análisis. Usando fallback de servicio por defecto: {error}"
                );
                self.status_text =
                    format!("{error} · usando la configuración por defecto del proveedor de IA");
                fallback_summary_service(self.ai_provider)
            }
        };

        self.runtime.spawn(async move {
            // 1. Status: fetching
            let _ = tx.send(BackgroundMessage::Status(
                "🔍 Obteniendo transcripción de YouTube...".into(),
            ));

            let transcript =
                match super::use_cases::fetch_transcript(&state, &url, &languages).await {
                    Ok(t) => t,
                    Err(error) => {
                        let _ = tx.send(BackgroundMessage::Error(error.to_string()));
                        return;
                    }
                };

            // 2. Status: summarizing
            let _ = tx.send(BackgroundMessage::Status(
                "🤖 Generando resumen con IA...".into(),
            ));

            let message = match super::use_cases::summarize_transcript(
                &summary_service,
                &transcript,
                output_style,
                output_style_index,
                ui_language,
            )
            .await
            {
                Ok(view) => BackgroundMessage::Success(view),
                Err(error) => BackgroundMessage::Error(error.to_string()),
            };
            let _ = tx.send(message);
        });
    }

    pub(super) fn handle_background_messages(&mut self) {
        while let Ok(message) = self.rx.try_recv() {
            // Status and progress messages keep busy=true
            let releases_busy = !matches!(
                &message,
                BackgroundMessage::Status(_)
                    | BackgroundMessage::DashboardCountsUpdated { .. }
                    | BackgroundMessage::ImportProgress { .. }
                    | BackgroundMessage::AutoQueueProgress { .. }
                    | BackgroundMessage::ReprocessSegmentsProgress { .. }
                    | BackgroundMessage::ReprocessSummariesProgress { .. }
                    | BackgroundMessage::WhisperListProgress { .. }
            );
            if releases_busy {
                self.busy = false;
            }
            match message {
                BackgroundMessage::Success(result) => {
                    info!(
                        "analysis success: video_id={} transcript_chars={} ai_status={}",
                        result.video_id, result.transcript_char_count, result.ai_status
                    );
                    self.source_url = result.source_url.clone();
                    self.video_meta = result.video_meta.clone();
                    self.summary = result.summary.clone();
                    self.key_points_text = result.key_points_text.clone();
                    self.share_text = result.share_text.clone();
                    self.transcript_text = result.transcript_text.clone();
                    self.segments = result.segments.clone();
                    self.status_text = result.ai_status.clone();
                    self.chat_messages.push(ChatMessage {
                        role: ChatRole::Assistant,
                        content: self.ui_language.text("status_context_ready").into(),
                    });
                    self.save_current_result_to_db(&result);
                    self.share_link_resolved_text.clear();
                    self.invalidate_dashboard_counts();
                }
                BackgroundMessage::ChatSuccess {
                    reply,
                    replace_share_text,
                } => {
                    info!(
                        "chat success: replace_share_text={} reply_chars={}",
                        replace_share_text,
                        reply.chars().count()
                    );
                    if replace_share_text {
                        self.share_text = reply.clone();
                        self.status_text = self.ui_language.text("status_improved").into();
                    } else {
                        self.status_text = self.ui_language.text("status_chat_ready").into();
                    }

                    self.chat_messages.push(ChatMessage {
                        role: ChatRole::Assistant,
                        content: reply,
                    });
                }
                BackgroundMessage::ModelsLoaded(models) => {
                    info!("models loaded: count={}", models.len());
                    if !models.is_empty() {
                        let active_model = self.active_model().trim().to_string();
                        self.model_options = models;
                        if !active_model.is_empty()
                            && !self
                                .model_options
                                .iter()
                                .any(|model| model == &active_model)
                        {
                            self.model_options.insert(0, active_model);
                        }
                        self.status_text = format!(
                            "{} · {} {} · {}",
                            self.ai_provider.label(),
                            self.model_options.len(),
                            self.ui_language.text("models_noun"),
                            self.provider_endpoint_label()
                        );
                    }
                }
                BackgroundMessage::ImportProgress { current, total } => {
                    self.import_progress_current = current;
                    self.import_progress_total = total;
                    self.history_import_status =
                        format!("Procesando {current} / {total} videos...");
                }
                BackgroundMessage::ImportComplete {
                    new_count,
                    updated_count,
                    entries,
                } => {
                    self.history_entries = entries;
                    self.history_import_status =
                        format!("Nuevos: {new_count} | Actualizados: {updated_count}");
                    self.importing_history = false;
                    self.refresh_history_page();
                    self.invalidate_dashboard_counts();
                }
                BackgroundMessage::AutoQueueProgress {
                    current,
                    total,
                    video_id,
                } => {
                    self.auto_current = current;
                    self.auto_total = total;
                    let remaining = total.saturating_sub(current);
                    self.auto_status = format!(
                        "Analizando video {current}/{total} (faltan {remaining}): {video_id}"
                    );
                }
                BackgroundMessage::AutoQueueItemComplete { video_id, result } => {
                    self.segments = result.segments.clone();
                    self.save_current_result_to_db(&result);
                    let remaining = self.auto_total.saturating_sub(self.auto_current);
                    self.auto_status = format!(
                        "✅ Video {} guardado | {}/{} completados | {} faltan",
                        video_id, self.auto_current, self.auto_total, remaining
                    );
                    if !self.auto_stop_requested {
                        self.process_next_auto_queue();
                    }
                    self.invalidate_dashboard_counts();
                }
                BackgroundMessage::AutoQueueError {
                    video_id,
                    error,
                    is_fatal,
                } => {
                    warn!(
                        "auto_queue error: video_id={} is_fatal={} error={}",
                        video_id, is_fatal, error
                    );
                    self.persist_transcript_failure(&video_id, &error);
                    if is_fatal {
                        self.auto_processing = false;
                        self.auto_status = format!("🛑 DETENIDO en video {}: {}", video_id, error);
                        self.status_text = format!("Error fatal en auto-proceso: {error}");
                    } else {
                        let remaining = self.auto_total.saturating_sub(self.auto_current);
                        self.auto_status = format!(
                            "⚠️  Error en {} (continúa): {} | {}/{} | {} faltan",
                            video_id, error, self.auto_current, self.auto_total, remaining
                        );
                        if !self.auto_stop_requested {
                            self.process_next_auto_queue();
                        }
                    }
                }
                BackgroundMessage::AutoQueueComplete => {
                    self.auto_processing = false;
                    self.auto_status =
                        "🎉 Auto-proceso completado - todos los videos analizados".to_string();
                    self.refresh_history_page();
                    self.invalidate_dashboard_counts();
                }
                BackgroundMessage::ReprocessSegmentsProgress {
                    current,
                    total,
                    video_id,
                } => {
                    self.reprocess_segments_current = current;
                    self.reprocess_segments_total = total;
                    self.reprocess_segments_status = if self.transcript_only_mode {
                        format!("Capturando transcript {current}/{total}: {video_id}")
                    } else {
                        format!("Reprocesando tiempos {current}/{total}: {video_id}")
                    };
                }
                BackgroundMessage::ReprocessSegmentsItemComplete { video_id } => {
                    let remaining = self
                        .reprocess_segments_total
                        .saturating_sub(self.reprocess_segments_current);
                    self.reprocess_segments_status = if self.transcript_only_mode {
                        format!(
                            "✅ Transcript guardado para {} | {}/{} | {} faltan",
                            video_id,
                            self.reprocess_segments_current,
                            self.reprocess_segments_total,
                            remaining
                        )
                    } else {
                        format!(
                            "✅ Tiempos guardados para {} | {}/{} | {} faltan",
                            video_id,
                            self.reprocess_segments_current,
                            self.reprocess_segments_total,
                            remaining
                        )
                    };
                    if !self.reprocess_segments_stop_requested {
                        self.process_next_reprocess_segment();
                    }
                }
                BackgroundMessage::ReprocessSegmentsError {
                    video_id,
                    error,
                    is_fatal,
                } => {
                    warn!(
                        "reprocess_segments error: video_id={} error={}",
                        video_id, error
                    );
                    let remaining = self
                        .reprocess_segments_total
                        .saturating_sub(self.reprocess_segments_current);
                    self.reprocess_segments_status = format!(
                        "⚠️ Error en {}: {}{} | {}/{} | {} faltan",
                        video_id,
                        error,
                        if is_fatal { " (fatal)" } else { "" },
                        self.reprocess_segments_current,
                        self.reprocess_segments_total,
                        remaining
                    );
                    self.persist_transcript_failure(&video_id, &error);
                    if is_fatal {
                        self.reprocess_segments_processing = false;
                        self.reprocess_segments_stop_requested = true;
                        self.status_text = format!(
                            "🛑 Captura/reproceso detenido por bloqueo anti-bot/fatal: {}",
                            error
                        );
                    } else if !self.reprocess_segments_stop_requested {
                        self.process_next_reprocess_segment();
                    }
                }
                BackgroundMessage::ReprocessSegmentsComplete { processed, failed } => {
                    self.reprocess_segments_processing = false;
                    self.reprocess_segments_status = if self.transcript_only_mode {
                        format!(
                            "🎉 Captura de transcript completada: {} guardados, {} fallidos",
                            processed, failed
                        )
                    } else {
                        format!(
                            "🎉 Reproceso completado: {} guardados, {} fallidos",
                            processed, failed
                        )
                    };
                    self.transcript_only_mode = false;
                    self.refresh_history_page();
                    self.invalidate_dashboard_counts();
                }
                BackgroundMessage::ReprocessSummariesProgress {
                    current,
                    total,
                    video_id,
                } => {
                    self.reprocess_summaries_current = current;
                    self.reprocess_summaries_total = total;
                    self.reprocess_summaries_status =
                        format!("Reprocesando resumen {current}/{total}: {video_id}");
                }
                BackgroundMessage::ReprocessSummariesItemComplete { video_id, result } => {
                    self.segments = result.segments.clone();
                    self.save_current_result_to_db(&result);
                    let remaining = self
                        .reprocess_summaries_total
                        .saturating_sub(self.reprocess_summaries_current);
                    self.reprocess_summaries_status = format!(
                        "✅ Resumen regenerado para {} | {}/{} | {} faltan",
                        video_id,
                        self.reprocess_summaries_current,
                        self.reprocess_summaries_total,
                        remaining
                    );
                    if !self.reprocess_summaries_stop_requested {
                        self.process_next_reprocess_summary();
                    }
                    self.invalidate_dashboard_counts();
                }
                BackgroundMessage::ReprocessSummariesError {
                    video_id,
                    error,
                    is_fatal,
                } => {
                    warn!(
                        "reprocess_summaries error: video_id={} error={}",
                        video_id, error
                    );
                    let remaining = self
                        .reprocess_summaries_total
                        .saturating_sub(self.reprocess_summaries_current);
                    self.reprocess_summaries_status = format!(
                        "⚠️ Error en resumen {}: {}{} | {}/{} | {} faltan",
                        video_id,
                        error,
                        if is_fatal { " (fatal)" } else { "" },
                        self.reprocess_summaries_current,
                        self.reprocess_summaries_total,
                        remaining
                    );
                    if is_fatal {
                        self.reprocess_summaries_processing = false;
                        self.reprocess_summaries_stop_requested = true;
                        self.status_text = format!(
                            "🛑 Reproceso de resúmenes detenido por error fatal: {}",
                            error
                        );
                    } else if !self.reprocess_summaries_stop_requested {
                        self.process_next_reprocess_summary();
                    }
                }
                BackgroundMessage::ReprocessSummariesComplete { processed, failed } => {
                    self.reprocess_summaries_processing = false;
                    self.reprocess_summaries_status = format!(
                        "🎉 Reproceso de resúmenes completado: {} regenerados, {} fallidos",
                        processed, failed
                    );
                    self.refresh_history_page();
                    self.invalidate_dashboard_counts();
                }
                BackgroundMessage::Error(error) => {
                    error!("background error: {error}");
                    self.status_text = format!("Error: {error}");
                    self.importing_history = false;
                    self.auto_processing = false;
                    self.reprocess_summaries_processing = false;
                    self.whisper_processing = false;
                    self.invalidate_dashboard_counts();
                }
                BackgroundMessage::Status(text) => {
                    info!("background status: {text}");
                    self.status_text = text;
                }
                BackgroundMessage::WhisperListProgress { current, total } => {
                    self.whisper_current = current;
                    self.whisper_total = total;
                    self.whisper_status = format!("Preparando lista Whisper {current}/{total}");
                }
                BackgroundMessage::WhisperListComplete { total, content } => {
                    self.whisper_processing = false;
                    self.whisper_candidates_text = content;
                    let was_stopped = self.whisper_stop_requested;
                    self.whisper_stop_requested = false;
                    self.whisper_status = if total == 0 {
                        "No hay pendientes para Whisper".to_string()
                    } else if was_stopped {
                        format!("Lista Whisper parcial lista: {total} videos")
                    } else {
                        format!("Lista Whisper lista: {total} videos")
                    };
                    self.invalidate_dashboard_counts();
                }
                BackgroundMessage::DashboardCountsUpdated { counts } => {
                    if let Some(counts) = counts {
                        self.dashboard_counts = counts;
                    }
                    self.dashboard_last_refresh = Some(Instant::now());
                    self.dashboard_refresh_in_flight = false;
                }
            }
        }
    }

    pub(super) fn start_chat_request(&mut self, improve_share_text: bool) {
        if self.busy {
            return;
        }

        if self.transcript_text.trim().is_empty() {
            self.status_text = self.ui_language.text("status_need_transcript").into();
            return;
        }

        let user_prompt = self.chat_input.trim().to_string();
        if !improve_share_text && user_prompt.is_empty() {
            self.status_text = self.ui_language.text("status_need_question").into();
            return;
        }

        if improve_share_text {
            let prompt = if user_prompt.is_empty() {
                "Mejora el texto listo para pegar ya creado. Mantén el orden actual: texto inicial, Resumen, Puntos Importantes y URL final. Hazlo más claro, más potente y más natural, sin inventar nada.".to_string()
            } else {
                format!(
                    "Mejora el texto listo para pegar ya creado. Mantén el orden actual: texto inicial, Resumen, Puntos Importantes y URL final. Instrucciones extra del usuario: {}",
                    user_prompt
                )
            };

            self.chat_messages.push(ChatMessage {
                role: ChatRole::User,
                content: format!("Mejorar texto final: {prompt}"),
            });

            self.spawn_chat_task(prompt, true);
        } else {
            self.chat_messages.push(ChatMessage {
                role: ChatRole::User,
                content: user_prompt.clone(),
            });
            self.spawn_chat_task(user_prompt, false);
        }

        self.chat_input.clear();
        self.busy = true;
        self.status_text = self.ui_language.text("status_consulting_ai").into();
    }

    pub(super) fn refresh_models(&mut self) {
        let tx = self.tx.clone();
        let summary_service = match self.summary_service_for_current_settings() {
            Ok(service) => service,
            Err(error) => {
                self.status_text = error;
                self.busy = false;
                return;
            }
        };
        info!(
            "models refresh: provider={} models_url={} api_token={}",
            summary_service.provider().as_str(),
            summary_service.models_url(),
            if summary_service.has_api_token() {
                "set"
            } else {
                "unset"
            }
        );
        self.busy = true;
        self.status_text = format!(
            "{} {}",
            self.ui_language.text("status_loading_models"),
            self.provider_endpoint_label()
        );

        self.runtime.spawn(async move {
            let message = match summary_service.list_models().await {
                Ok(models) => BackgroundMessage::ModelsLoaded(models),
                Err(error) => BackgroundMessage::Error(error.to_string()),
            };
            let _ = tx.send(message);
        });
    }

    fn spawn_chat_task(&self, user_prompt: String, replace_share_text: bool) {
        let tx = self.tx.clone();
        let transcript_text = self.transcript_text.clone();
        let share_text = self.share_text.clone();
        let source_url = self.source_url.clone();
        let response_language = self.ui_language.code().to_string();
        let summary_service = match self.summary_service_for_current_settings() {
            Ok(service) => service,
            Err(error) => {
                warn!(
                    "Configuración de IA inválida para chat. Usando fallback de servicio por defecto: {error}"
                );
                fallback_summary_service(self.ai_provider)
            }
        };

        self.runtime.spawn(async move {
            let message = match summary_service
                .ask_about_video(
                    &source_url,
                    &transcript_text,
                    &share_text,
                    &user_prompt,
                    replace_share_text,
                    &response_language,
                )
                .await
            {
                Ok(reply) => BackgroundMessage::ChatSuccess {
                    reply,
                    replace_share_text,
                },
                Err(error) => BackgroundMessage::Error(error.to_string()),
            };
            let _ = tx.send(message);
        });
    }

    pub(super) fn copy_share_text(&mut self) {
        match Clipboard::new() {
            Ok(mut cb) => match cb.set_text(self.share_text.clone()) {
                Ok(()) => {
                    self.status_text = self.ui_language.text("clipboard_ok").into();
                    self.copy_feedback_started_at = Some(Instant::now());
                }
                Err(err) => self.status_text = format!("No pude copiar al portapapeles: {err}"),
            },
            Err(err) => {
                self.status_text = format!("No pude abrir el portapapeles: {err}");
            }
        }
    }

    fn save_current_result_to_db(&mut self, result: &ResultViewModel) {
        let Some(conn) = self.db_conn.as_mut() else {
            warn!("[DB] db_conn is None, cannot save");
            return;
        };
        if result.video_id.is_empty() {
            warn!("[DB] video_id is empty, cannot save");
            return;
        }
        info!("[DB] Saving video_id={}", result.video_id);
        let now = chrono::Local::now().to_rfc3339();
        let entry = VideoEntry {
            id: 0,
            video_id: result.video_id.clone(),
            source_url: result.source_url.clone(),
            title: result.title.clone(),
            channel: result.channel.clone(),
            summary: result.summary.clone(),
            key_points: result.key_points_text.clone(),
            chat_text: result.chat_text.clone(),
            share_text: result.share_text.clone(),
            transcript_text: result.transcript_text.clone(),
            transcript_char_count: result.transcript_char_count as i64,
            ai_status: result.ai_status.clone(),
            language_label: result.language_label.clone(),
            is_generated: result.is_generated,
            subtitle_kind: result.subtitle_kind.clone(),
            output_style: result.output_style.clone(),
            output_style_index: result.output_style_index as i64,
            ui_language: result.ui_language.clone(),
            model_name: result.model_name.clone(),
            ollama_endpoint: result.ollama_endpoint.clone(),
            video_meta: result.video_meta.clone(),
            watched_at: None,
            watched_at_sortable: 0,
            created_at: now,
        };
        if let Err(e) = db::save_video(conn, &entry) {
            error!("[DB] Failed to save video to db: {e}");
        } else {
            info!("[DB] Video saved successfully");
            if let Err(e) = db::save_segments(conn, &result.video_id, &result.segments) {
                error!("[DB] Failed to save segments: {e}");
            }
            let share_service = ShareLinkService::from_env();
            match share_service.create_link(conn, &result.video_id, &result.share_text) {
                Ok(link) => {
                    let base = std::env::var("CLIPTUBE_SHARE_BASE_URL")
                        .unwrap_or_else(|_| "cliptube://share/".to_string());
                    let share_url = format!("{}/{}", base.trim_end_matches('/'), link.token);
                    info!("[SHARE] Link generado: {share_url}");
                    self.latest_share_link = share_url;
                }
                Err(e) => {
                    error!("[SHARE] No se pudo generar link: {e}");
                }
            }
            self.refresh_history_page();
        }
    }

    pub(super) fn load_video_from_db(&mut self, entry: &VideoEntry) {
        self.url = entry.source_url.clone();
        self.source_url = entry.source_url.clone();
        self.summary = entry.summary.clone();
        self.key_points_text = entry.key_points.clone();
        self.chat_input = String::new();
        self.share_text = entry.share_text.clone();
        self.transcript_text = entry.transcript_text.clone();
        self.video_meta = entry.video_meta.clone();
        if let Ok(style_index) = usize::try_from(entry.output_style_index) {
            self.output_style_index = style_index;
        }
        // The stored model and endpoint are provenance of how this video was
        // summarized, shown from the history entry itself. They must not rewrite
        // the active provider's configuration: a video produced with OpenCode
        // would otherwise replace the Ollama model (and the reverse).
        if !entry.language_label.is_empty() {
            // Stored video_meta already contains language info
        }
        self.segments = if let Some(conn) = self.db_conn.as_ref() {
            db::load_segments(conn, &entry.video_id).unwrap_or_default()
        } else {
            Vec::new()
        };
        self.chat_messages = vec![
            ChatMessage {
                role: ChatRole::Assistant,
                content: self.ui_language.text("chat_initial").to_string(),
            },
            ChatMessage {
                role: ChatRole::Assistant,
                content: self.ui_language.text("status_context_ready").to_string(),
            },
        ];
        self.status_text = self.ui_language.text("status_context_ready").into();
    }

    pub(super) fn import_youtube_history(&mut self) {
        let path = self.history_file_path.trim().to_string();
        if let Err(message) = validate_history_import_path(&path) {
            self.history_import_status = message;
            return;
        }
        self.importing_history = true;
        self.import_progress_current = 0;
        self.import_progress_total = 0;
        self.history_import_status = "Leyendo archivo HTML...".to_string();

        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let message = match history::parse_watch_history(&path) {
                Ok(entries) => {
                    let total = entries.len();
                    let mut new_count = 0;
                    let mut updated_count = 0;

                    // Open a separate DB connection in this thread
                    match db::open_db() {
                        Ok(conn) => {
                            for (i, entry) in entries.into_iter().enumerate() {
                                let _ = tx.send(BackgroundMessage::ImportProgress {
                                    current: i + 1,
                                    total,
                                });
                                let exists =
                                    db::video_exists(&conn, &entry.video_id).unwrap_or(false);
                                if !exists {
                                    let watched_at_sortable = entry
                                        .watched_at
                                        .as_ref()
                                        .map(|d| db::parse_spanish_date(d))
                                        .unwrap_or(0);
                                    let db_entry = VideoEntry {
                                        id: 0,
                                        video_id: entry.video_id,
                                        source_url: entry.source_url,
                                        title: Some(entry.title),
                                        channel: Some(entry.channel),
                                        summary: String::new(),
                                        key_points: String::new(),
                                        chat_text: String::new(),
                                        share_text: String::new(),
                                        transcript_text: String::new(),
                                        transcript_char_count: 0,
                                        ai_status: String::new(),
                                        language_label: String::new(),
                                        is_generated: false,
                                        subtitle_kind: String::new(),
                                        output_style: String::new(),
                                        output_style_index: 0,
                                        ui_language: String::new(),
                                        model_name: String::new(),
                                        ollama_endpoint: String::new(),
                                        video_meta: String::new(),
                                        watched_at: entry.watched_at,
                                        watched_at_sortable,
                                        created_at: chrono::Local::now().to_rfc3339(),
                                    };
                                    if db::save_video(&conn, &db_entry).is_ok() {
                                        new_count += 1;
                                    }
                                } else {
                                    let title_ref = entry.title.as_str();
                                    let channel_ref = entry.channel.as_str();
                                    let watched_ref = entry.watched_at.as_deref();
                                    match db::update_history_fields(
                                        &conn,
                                        &entry.video_id,
                                        Some(title_ref),
                                        Some(channel_ref),
                                        watched_ref,
                                    ) {
                                        Ok(true) => updated_count += 1,
                                        Ok(false) => {}
                                        Err(e) => error!("Update history fields failed: {e}"),
                                    }
                                }
                            }
                            let entries = db::load_videos(&conn).unwrap_or_default();
                            BackgroundMessage::ImportComplete {
                                new_count,
                                updated_count,
                                entries,
                            }
                        }
                        Err(e) => BackgroundMessage::Error(format!("DB error: {e}")),
                    }
                }
                Err(e) => BackgroundMessage::Error(format!("Parse error: {e}")),
            };
            let _ = tx.send(message);
        });
    }

    pub(super) fn start_reprocess_segments(&mut self) {
        if self.reprocess_segments_processing {
            return;
        }
        let Some(conn) = self.db_conn.as_ref() else {
            self.reprocess_segments_status = "DB no disponible".to_string();
            return;
        };
        let pending: Vec<String> = match db::load_videos_without_segments(conn) {
            Ok(entries) => entries.into_iter().map(|e| e.source_url).collect(),
            Err(e) => {
                self.reprocess_segments_status = format!("Error cargando videos: {e}");
                return;
            }
        };
        if pending.is_empty() {
            self.reprocess_segments_status = "Todos los videos ya tienen tiempos".to_string();
            return;
        }
        self.reprocess_segments_processing = true;
        self.transcript_only_mode = false;
        self.clear_transcript_failure_buckets();
        self.reprocess_segments_stop_requested = false;
        self.reprocess_segments_queue = pending;
        self.reprocess_segments_current = 0;
        self.reprocess_segments_total = self.reprocess_segments_queue.len();
        self.reprocess_segments_status = format!(
            "Iniciando reproceso de tiempos para {} videos...",
            self.reprocess_segments_total
        );
        self.process_next_reprocess_segment();
    }

    pub(super) fn start_transcript_only_processing(&mut self) {
        if self.reprocess_segments_processing {
            return;
        }
        let Some(conn) = self.db_conn.as_ref() else {
            self.reprocess_segments_status = "DB no disponible".to_string();
            return;
        };
        let pending: Vec<String> = match db::load_videos_without_transcript(conn) {
            Ok(entries) => entries.into_iter().map(|e| e.source_url).collect(),
            Err(e) => {
                self.reprocess_segments_status = format!("Error cargando videos: {e}");
                return;
            }
        };
        info!(
            "[TRANSCRIPT-ONLY] Loaded pending transcript queue | total={} missing={} error_marked={}",
            pending.len(),
            db::count_missing_transcripts(conn).unwrap_or(0),
            db::count_transcript_errors(conn).unwrap_or(0)
        );
        if pending.is_empty() {
            self.reprocess_segments_status = "No hay videos sin transcript".to_string();
            return;
        }
        self.reprocess_segments_processing = true;
        self.reprocess_segments_stop_requested = false;
        self.transcript_only_mode = true;
        self.clear_transcript_failure_buckets();
        self.reprocess_segments_queue = pending;
        self.reprocess_segments_current = 0;
        self.reprocess_segments_total = self.reprocess_segments_queue.len();
        self.reprocess_segments_status = format!(
            "Iniciando captura solo transcript para {} videos (pausa 5s)...",
            self.reprocess_segments_total
        );
        self.process_next_reprocess_segment();
    }

    pub(super) fn stop_reprocess_segments(&mut self) {
        self.reprocess_segments_stop_requested = true;
        self.reprocess_segments_processing = false;
        self.reprocess_segments_status = if self.transcript_only_mode {
            "Captura de transcript detenida por usuario".to_string()
        } else {
            "Reproceso de tiempos detenido por usuario".to_string()
        };
        self.transcript_only_mode = false;
    }

    fn process_next_reprocess_segment(&mut self) {
        if self.reprocess_segments_stop_requested || self.reprocess_segments_queue.is_empty() {
            let processed = self.reprocess_segments_current;
            let failed = self.reprocess_segments_total.saturating_sub(processed);
            let _ = self
                .tx
                .send(BackgroundMessage::ReprocessSegmentsComplete { processed, failed });
            return;
        }
        let url = self.reprocess_segments_queue.remove(0);
        self.reprocess_segments_current += 1;
        let current = self.reprocess_segments_current;
        let total = self.reprocess_segments_total;

        let video_id = match crate::transcript_helpers::extract_video_id(&url) {
            Ok(id) => id,
            Err(_) => {
                let _ = self.tx.send(BackgroundMessage::ReprocessSegmentsError {
                    video_id: url,
                    error: "URL inválida".to_string(),
                    is_fatal: false,
                });
                return;
            }
        };

        let _ = self.tx.send(BackgroundMessage::ReprocessSegmentsProgress {
            current,
            total,
            video_id: video_id.clone(),
        });

        let state = self.state.clone();
        let tx = self.tx.clone();
        let languages = parse_languages(&self.languages);

        self.runtime.spawn(async move {
            let delay_ms = std::env::var("CLIPTUBE_TRANSCRIPT_ONLY_DELAY_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(3000);
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;

            match state.transcript_service.fetch(&url, &languages).await {
                Ok(bundle) => match db::open_db() {
                    Ok(conn) => {
                        if let Err(e) = db::update_transcript_text(
                            &conn,
                            &video_id,
                            &bundle.full_text,
                            bundle.full_text.chars().count() as i64,
                            &bundle.language_label,
                            bundle.is_generated,
                        ) {
                            let _ = tx.send(BackgroundMessage::ReprocessSegmentsError {
                                video_id: video_id.clone(),
                                error: format!("DB transcript update error: {e}"),
                                is_fatal: false,
                            });
                            return;
                        }
                        if let Err(e) = db::save_segments(&conn, &video_id, &bundle.segments) {
                            let _ = tx.send(BackgroundMessage::ReprocessSegmentsError {
                                video_id: video_id.clone(),
                                error: format!("DB error: {e}"),
                                is_fatal: false,
                            });
                        } else {
                            let _ = tx.send(BackgroundMessage::ReprocessSegmentsItemComplete {
                                video_id: video_id.clone(),
                            });
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(BackgroundMessage::ReprocessSegmentsError {
                            video_id: video_id.clone(),
                            error: format!("DB open error: {e}"),
                            is_fatal: false,
                        });
                    }
                },
                Err(error) => {
                    let is_fatal = error.is_fatal_for_batch();
                    let _ = tx.send(BackgroundMessage::ReprocessSegmentsError {
                        video_id: video_id.clone(),
                        error: error.to_string(),
                        is_fatal,
                    });
                }
            }
        });
    }

    pub(super) fn start_auto_processing(&mut self) {
        if self.auto_processing {
            return;
        }
        let Some(conn) = self.db_conn.as_ref() else {
            self.auto_status = "DB no disponible".to_string();
            return;
        };
        // Load all videos without summary
        let pending: Vec<String> = match db::load_videos_pending_summaries(conn) {
            Ok(entries) => entries
                .into_iter()
                .filter(|e| e.summary.is_empty())
                .map(|e| e.source_url)
                .collect(),
            Err(e) => {
                self.auto_status = format!("Error cargando videos: {e}");
                return;
            }
        };
        if pending.is_empty() {
            self.auto_status = "No hay videos pendientes".to_string();
            return;
        }
        self.auto_processing = true;
        self.auto_stop_requested = false;
        self.auto_queue = pending;
        self.auto_current = 0;
        self.auto_total = self.auto_queue.len();
        self.auto_status = format!("Iniciando auto-proceso de {} videos...", self.auto_total);
        self.process_next_auto_queue();
    }

    pub(super) fn retry_pending_and_failed(&mut self) {
        if self.auto_processing {
            return;
        }
        let Some(conn) = self.db_conn.as_ref() else {
            self.auto_status = "DB no disponible".to_string();
            return;
        };
        let pending: Vec<String> = match db::load_videos_pending_summaries(conn) {
            Ok(entries) => entries
                .into_iter()
                .filter(|e| e.summary.is_empty())
                .map(|e| e.source_url)
                .collect(),
            Err(e) => {
                self.auto_status = format!("Error cargando videos: {e}");
                return;
            }
        };
        if pending.is_empty() {
            self.auto_status = "No hay pendientes/fallidos para reintentar".to_string();
            return;
        }
        self.auto_processing = true;
        self.auto_stop_requested = false;
        self.auto_queue = pending;
        self.auto_current = 0;
        self.auto_total = self.auto_queue.len();
        self.auto_status = format!(
            "Iniciando reintento de {} videos (pendientes/fallidos)...",
            self.auto_total
        );
        self.process_next_auto_queue();
    }

    /// Retry a single error-marked entry from the history error list: clears the
    /// mark, then re-enqueues into the summary-reprocess queue when a stored
    /// transcript exists (fix 9 reuse), or into the transcript-only queue when
    /// the transcript is empty (fresh fetch). Counts move 1:1 between buckets.
    pub(super) fn retry_transcript_entry(&mut self, video_id: &str) {
        if self.busy
            || self.auto_processing
            || self.reprocess_segments_processing
            || self.reprocess_summaries_processing
        {
            info!("retry_transcript_entry ignored: busy processing active");
            return;
        }

        let has_stored_transcript = {
            let Some(conn) = self.db_conn.as_ref() else {
                self.status_text = "DB no disponible".to_string();
                return;
            };
            let entry = db::load_video_by_id(conn, video_id).ok().flatten();
            if let Err(e) = db::clear_transcript_error(conn, video_id) {
                error!("Failed to clear transcript error for {video_id}: {e}");
                self.status_text = format!("No se pudo limpiar el error: {e}");
                return;
            }
            entry
                .map(|e| !e.transcript_text.trim().is_empty())
                .unwrap_or(false)
        };

        if has_stored_transcript {
            if !self.reprocess_summaries_queue.iter().any(|v| v == video_id) {
                self.reprocess_summaries_queue.push(video_id.to_string());
            }
            if !self.reprocess_summaries_processing {
                self.reprocess_summaries_processing = true;
                self.reprocess_summaries_stop_requested = false;
                self.reprocess_summaries_current = 0;
                self.reprocess_summaries_total = self.reprocess_summaries_queue.len();
                self.reprocess_summaries_status =
                    format!("Reintentando resumen para {video_id} (transcript guardado)...");
                self.process_next_reprocess_summary();
            }
        } else {
            let source_url = {
                let Some(conn) = self.db_conn.as_ref() else {
                    return;
                };
                db::load_video_by_id(conn, video_id)
                    .ok()
                    .flatten()
                    .map(|e| e.source_url)
                    .unwrap_or_else(|| format!("https://www.youtube.com/watch?v={video_id}"))
            };
            if !self
                .reprocess_segments_queue
                .iter()
                .any(|url| url == &source_url)
            {
                self.reprocess_segments_queue.push(source_url);
            }
            if !self.reprocess_segments_processing {
                self.reprocess_segments_processing = true;
                self.reprocess_segments_stop_requested = false;
                self.transcript_only_mode = true;
                self.reprocess_segments_current = 0;
                self.reprocess_segments_total = self.reprocess_segments_queue.len();
                self.reprocess_segments_status =
                    format!("Reintentando transcript para {video_id}...");
                self.process_next_reprocess_segment();
            }
        }

        self.refresh_history_page();
        self.invalidate_dashboard_counts();
    }

    pub(super) fn start_reprocess_summaries(&mut self) {
        if self.reprocess_summaries_processing {
            return;
        }
        let Some(conn) = self.db_conn.as_ref() else {
            self.reprocess_summaries_status = "DB no disponible".to_string();
            return;
        };
        let pending: Vec<String> = match db::load_videos(conn) {
            Ok(entries) => entries
                .into_iter()
                .filter(|e| e.summary_reprocess_needed() && !e.transcript_text.trim().is_empty())
                .map(|e| e.video_id)
                .collect(),
            Err(e) => {
                self.reprocess_summaries_status = format!("Error cargando videos: {e}");
                return;
            }
        };
        if pending.is_empty() {
            self.reprocess_summaries_status = "No hay resúmenes para reprocesar".to_string();
            return;
        }
        self.reprocess_summaries_processing = true;
        self.reprocess_summaries_stop_requested = false;
        self.reprocess_summaries_queue = pending;
        self.reprocess_summaries_current = 0;
        self.reprocess_summaries_total = self.reprocess_summaries_queue.len();
        self.reprocess_summaries_status = format!(
            "Iniciando reproceso de {} resúmenes...",
            self.reprocess_summaries_total
        );
        self.process_next_reprocess_summary();
    }

    pub(super) fn stop_reprocess_summaries(&mut self) {
        self.reprocess_summaries_stop_requested = true;
        self.reprocess_summaries_processing = false;
        self.reprocess_summaries_status = "Reproceso de resúmenes detenido por usuario".to_string();
    }

    fn process_next_reprocess_summary(&mut self) {
        if self.reprocess_summaries_stop_requested || self.reprocess_summaries_queue.is_empty() {
            let processed = self.reprocess_summaries_current;
            let failed = self.reprocess_summaries_total.saturating_sub(processed);
            let _ = self
                .tx
                .send(BackgroundMessage::ReprocessSummariesComplete { processed, failed });
            return;
        }
        let video_id = self.reprocess_summaries_queue.remove(0);
        self.reprocess_summaries_current += 1;
        let current = self.reprocess_summaries_current;
        let total = self.reprocess_summaries_total;
        let _ = self.tx.send(BackgroundMessage::ReprocessSummariesProgress {
            current,
            total,
            video_id: video_id.clone(),
        });

        let tx = self.tx.clone();
        let output_style_index = self.output_style_index;
        let output_style = parse_output_style_index(output_style_index);
        let ui_language = self.ui_language;
        let summary_service = match self.summary_service_for_current_settings() {
            Ok(service) => service,
            Err(error) => {
                warn!(
                    "Configuración de IA inválida para reproceso de resúmenes. Usando fallback de servicio por defecto: {error}"
                );
                fallback_summary_service(self.ai_provider)
            }
        };

        self.runtime.spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            match db::open_db() {
                Ok(conn) => match db::load_video_by_id(&conn, &video_id) {
                    Ok(Some(entry)) => {
                        let segments = db::load_segments(&conn, &video_id).unwrap_or_default();
                        match super::use_cases::rerun_summary_from_stored(
                            &entry,
                            segments,
                            &summary_service,
                            output_style,
                            output_style_index,
                            ui_language,
                        )
                        .await
                        {
                            Ok(result) => {
                                let _ =
                                    tx.send(BackgroundMessage::ReprocessSummariesItemComplete {
                                        video_id: video_id.clone(),
                                        result,
                                    });
                            }
                            Err(error) => {
                                let _ = tx.send(BackgroundMessage::ReprocessSummariesError {
                                    video_id: video_id.clone(),
                                    error: error.to_string(),
                                    is_fatal: is_fatal_error(&error),
                                });
                            }
                        }
                    }
                    Ok(None) => {
                        let _ = tx.send(BackgroundMessage::ReprocessSummariesError {
                            video_id: video_id.clone(),
                            error: "No existe en DB".to_string(),
                            is_fatal: false,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(BackgroundMessage::ReprocessSummariesError {
                            video_id: video_id.clone(),
                            error: format!("DB error: {e}"),
                            is_fatal: false,
                        });
                    }
                },
                Err(e) => {
                    let _ = tx.send(BackgroundMessage::ReprocessSummariesError {
                        video_id: video_id.clone(),
                        error: format!("DB open error: {e}"),
                        is_fatal: false,
                    });
                }
            }
        });
    }

    pub(super) fn stop_auto_processing(&mut self) {
        self.auto_stop_requested = true;
        self.auto_processing = false;
        self.auto_status = "Auto-proceso detenido por usuario".to_string();
    }

    fn process_next_auto_queue(&mut self) {
        if self.auto_stop_requested || self.auto_queue.is_empty() {
            let _ = self.tx.send(BackgroundMessage::AutoQueueComplete);
            return;
        }
        let url = self.auto_queue.remove(0);
        self.auto_current += 1;
        let current = self.auto_current;
        let total = self.auto_total;

        let video_id = match crate::transcript_helpers::extract_video_id(&url) {
            Ok(id) => id,
            Err(_) => {
                let _ = self.tx.send(BackgroundMessage::AutoQueueError {
                    video_id: url,
                    error: "URL inválida".to_string(),
                    is_fatal: false,
                });
                return;
            }
        };

        let _ = self.tx.send(BackgroundMessage::AutoQueueProgress {
            current,
            total,
            video_id: video_id.clone(),
        });

        let state = self.state.clone();
        let tx = self.tx.clone();
        let languages = parse_languages(&self.languages);
        let output_style_index = self.output_style_index;
        let output_style = parse_output_style_index(output_style_index);
        let ui_language = self.ui_language;
        let summary_service = match self.summary_service_for_current_settings() {
            Ok(service) => service,
            Err(error) => {
                warn!(
                    "Configuración de IA inválida para auto-proceso. Usando fallback de servicio por defecto: {error}"
                );
                fallback_summary_service(self.ai_provider)
            }
        };

        self.runtime.spawn(async move {
            // Wait 1 second between videos to avoid rate limiting
            tokio::time::sleep(Duration::from_secs(1)).await;

            // Fix 9: reuse the stored transcript when present (no YouTube re-fetch,
            // no extra 429 risk); otherwise fall back to a fresh analysis.
            // Sync queries only; the lock is never held across an await.
            let stored = {
                let guard = state
                    .background_db
                    .lock()
                    .expect("background db lock poisoned");
                guard.as_ref().and_then(|conn| {
                    let entry = db::load_video_by_id(conn, &video_id).ok().flatten()?;
                    if entry.transcript_text.trim().is_empty() {
                        None
                    } else {
                        let segments = db::load_segments(conn, &video_id).ok();
                        Some((entry, segments.unwrap_or_default()))
                    }
                })
            };

            let message = match stored {
                Some((entry, segments)) => {
                    match super::use_cases::rerun_summary_from_stored(
                        &entry,
                        segments,
                        &summary_service,
                        output_style,
                        output_style_index,
                        ui_language,
                    )
                    .await
                    {
                        Ok(result) => BackgroundMessage::AutoQueueItemComplete {
                            video_id: result.video_id.clone(),
                            result,
                        },
                        Err(error) => {
                            let error_str = error.to_string();
                            let is_fatal = is_fatal_error(&error);
                            BackgroundMessage::AutoQueueError {
                                video_id,
                                error: error_str,
                                is_fatal,
                            }
                        }
                    }
                }
                None => {
                    match super::use_cases::run_analysis(
                        &state,
                        &summary_service,
                        &url,
                        &languages,
                        output_style,
                        output_style_index,
                        ui_language,
                    )
                    .await
                    {
                        Ok(result) => BackgroundMessage::AutoQueueItemComplete {
                            video_id: result.video_id.clone(),
                            result,
                        },
                        Err(error) => {
                            let error_str = error.to_string();
                            let is_fatal = is_fatal_error(&error);
                            BackgroundMessage::AutoQueueError {
                                video_id,
                                error: error_str,
                                is_fatal,
                            }
                        }
                    }
                }
            };
            let _ = tx.send(message);
        });
    }

    pub(super) fn delete_history_entry(&mut self, video_id: &str) {
        let Some(conn) = self.db_conn.as_mut() else {
            return;
        };
        if let Err(e) = db::delete_video(conn, video_id) {
            error!("Failed to delete video: {e}");
        } else {
            self.refresh_history_page();
            self.invalidate_dashboard_counts();
        }
    }

    pub(super) fn copy_entry_share_text(&mut self, text: &str) {
        match Clipboard::new() {
            Ok(mut cb) => match cb.set_text(text.to_string()) {
                Ok(()) => {
                    self.status_text = self.ui_language.text("clipboard_ok").into();
                    self.copy_feedback_started_at = Some(Instant::now());
                }
                Err(err) => self.status_text = format!("No pude copiar al portapapeles: {err}"),
            },
            Err(err) => {
                self.status_text = format!("No pude abrir el portapapeles: {err}");
            }
        }
    }

    pub(super) fn copy_latest_share_link(&mut self) {
        if self.latest_share_link.trim().is_empty() {
            self.status_text = "No hay link compartible para copiar".to_string();
            return;
        }
        match Clipboard::new() {
            Ok(mut cb) => match cb.set_text(self.latest_share_link.clone()) {
                Ok(()) => {
                    self.status_text = "Link compartible copiado".to_string();
                    self.copy_feedback_started_at = Some(Instant::now());
                }
                Err(err) => self.status_text = format!("No pude copiar al portapapeles: {err}"),
            },
            Err(err) => {
                self.status_text = format!("No pude abrir el portapapeles: {err}");
            }
        }
    }

    pub(super) fn prepare_whisper_candidates(&mut self) {
        if self.whisper_processing {
            return;
        }
        let Some(conn) = self.db_conn.as_ref() else {
            self.status_text = "DB no disponible".to_string();
            return;
        };
        let entries = match db::load_videos_without_transcript(conn) {
            Ok(v) => v,
            Err(e) => {
                self.status_text = format!("Error preparando lista Whisper: {e}");
                return;
            }
        };
        info!(
            "[WHISPER] Loaded candidates | total={} missing={} error_marked={}",
            entries.len(),
            db::count_missing_transcripts(conn).unwrap_or(0),
            db::count_transcript_errors(conn).unwrap_or(0)
        );
        self.whisper_processing = true;
        self.whisper_stop_requested = false;
        self.whisper_cancel_token = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.whisper_current = 0;
        self.whisper_total = entries.len();
        self.whisper_status = format!("Iniciando lista Whisper para {} videos...", entries.len());
        let tx = self.tx.clone();
        let stop_flag_task = self.whisper_cancel_token.clone();
        self.whisper_status = format!(
            "Iniciando lista Whisper para {} videos... (puedes detener)",
            entries.len()
        );
        self.runtime.spawn(async move {
            let total = entries.len();
            let mut lines = Vec::with_capacity(total);
            for (idx, e) in entries.into_iter().enumerate() {
                if stop_flag_task.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = tx.send(BackgroundMessage::WhisperListComplete {
                        total: idx,
                        content: lines.join("\n"),
                    });
                    return;
                }
                lines.push(format!("{} | {}", e.video_id, e.source_url));
                let _ = tx.send(BackgroundMessage::WhisperListProgress {
                    current: idx + 1,
                    total,
                });
                if idx % 200 == 0 {
                    tokio::task::yield_now().await;
                }
            }
            let _ = tx.send(BackgroundMessage::WhisperListComplete {
                total,
                content: lines.join("\n"),
            });
        });
    }

    pub(super) fn stop_whisper_candidates(&mut self) {
        self.whisper_stop_requested = true;
        self.whisper_cancel_token
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.whisper_processing = false;
        self.whisper_status = "Generación de lista Whisper detenida".to_string();
    }

    pub(super) fn copy_whisper_candidates(&mut self) {
        if self.whisper_candidates_text.trim().is_empty() {
            self.status_text = "Primero genera la lista Whisper".to_string();
            return;
        }
        match Clipboard::new() {
            Ok(mut cb) => match cb.set_text(self.whisper_candidates_text.clone()) {
                Ok(()) => {
                    self.status_text = "Lista Whisper copiada".to_string();
                    self.copy_feedback_started_at = Some(Instant::now());
                }
                Err(err) => self.status_text = format!("No pude copiar al portapapeles: {err}"),
            },
            Err(err) => {
                self.status_text = format!("No pude abrir el portapapeles: {err}");
            }
        }
    }

    pub(super) fn resolve_share_link(&mut self) {
        let token = self
            .share_link_token_input
            .trim()
            .split('/')
            .next_back()
            .unwrap_or_default()
            .to_string();
        if token.is_empty() {
            self.status_text = "Ingresa un token o URL de link".to_string();
            return;
        }
        let Some(conn) = self.db_conn.as_ref() else {
            self.status_text = "DB no disponible".to_string();
            return;
        };
        let service = ShareLinkService::from_env();
        match service.resolve_link(conn, &token) {
            Ok(entry) => {
                self.share_link_resolved_text = entry.share_text;
                self.status_text = "Link resuelto correctamente".to_string();
            }
            Err(e) => {
                self.status_text = format!("No se pudo resolver link: {e}");
            }
        }
    }

    pub(super) fn revoke_share_link_by_input(&mut self) {
        let token = self
            .share_link_token_input
            .trim()
            .split('/')
            .next_back()
            .unwrap_or_default()
            .to_string();
        if token.is_empty() {
            self.status_text = "Ingresa un token o URL de link".to_string();
            return;
        }
        let Some(conn) = self.db_conn.as_ref() else {
            self.status_text = "DB no disponible".to_string();
            return;
        };
        let service = ShareLinkService::from_env();
        match service.revoke_link(conn, &token) {
            Ok(true) => {
                self.status_text = "Link revocado".to_string();
                self.share_link_resolved_text.clear();
            }
            Ok(false) => {
                self.status_text = "No existe ese link".to_string();
            }
            Err(e) => {
                self.status_text = format!("No se pudo revocar link: {e}");
            }
        }
    }

    pub(super) fn open_file_browser(&mut self) {
        self.show_file_browser = true;
        self.refresh_file_browser();
    }

    pub(super) fn refresh_file_browser(&mut self) {
        self.file_browser_entries.clear();
        if let Ok(entries) = std::fs::read_dir(&self.file_browser_current_dir) {
            let mut dirs = Vec::new();
            let mut files = Vec::new();
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
                if name.starts_with('.') {
                    continue;
                }
                if is_dir {
                    dirs.push((name, true));
                } else if name.ends_with(".html") {
                    files.push((name, false));
                }
            }
            dirs.sort_by_key(|a| a.0.to_lowercase());
            files.sort_by_key(|a| a.0.to_lowercase());
            self.file_browser_entries.push(("📁 ..".to_string(), true));
            self.file_browser_entries.extend(dirs);
            self.file_browser_entries.extend(files);
        }
    }

    pub(super) fn navigate_file_browser(&mut self, name: &str) {
        if name == ".." {
            if let Some(parent) = self.file_browser_current_dir.parent() {
                self.file_browser_current_dir = parent.to_path_buf();
            }
        } else {
            self.file_browser_current_dir.push(name);
        }
        self.refresh_file_browser();
    }

    pub(super) fn select_file_browser(&mut self, name: &str) {
        self.file_browser_current_dir.push(name);
        self.history_file_path = self.file_browser_current_dir.to_string_lossy().to_string();
        self.show_file_browser = false;
    }
}

fn is_fatal_error(error: &super::view_model::AppError) -> bool {
    match error {
        super::view_model::AppError::Transcript(te) => te.is_fatal_for_batch(),
        super::view_model::AppError::Summary(se) => se.is_fatal_for_batch(),
        super::view_model::AppError::Data(_) => false,
    }
}

pub(super) fn parse_output_style_index(index: usize) -> ai::OutputStyle {
    match index {
        1 => ai::OutputStyle::Executive,
        2 => ai::OutputStyle::Bullets,
        _ => ai::OutputStyle::Chat,
    }
}

fn parse_languages(input: &str) -> Vec<String> {
    let mut langs: Vec<String> = input
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| part.to_lowercase())
        .collect();

    if langs.is_empty() {
        langs.extend(
            UiLanguage::detect_system()
                .prefers_transcript_languages()
                .split(',')
                .map(|s| s.to_string()),
        );
    }

    langs
}

/// Rejects an empty history import path with a clear message (platform-neutral
/// default means the field starts empty; importing must be blocked until set).
pub(super) fn validate_history_import_path(path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        Err("Ruta vacía".to_string())
    } else {
        Ok(())
    }
}

/// First value that is non-blank after trimming, in priority order.
fn first_non_empty<'a>(values: impl IntoIterator<Item = Option<&'a str>>) -> Option<&'a str> {
    values
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty())
}

fn non_empty_or(value: &str, fallback: &str) -> String {
    first_non_empty([Some(value)])
        .unwrap_or(fallback)
        .to_string()
}

/// Environment defaults for the AI providers, injected so the resolution stays
/// testable without mutating the process environment.
#[derive(Default)]
pub(super) struct AiEnvDefaults {
    pub provider: Option<String>,
    pub opencode_chat_url: Option<String>,
    pub opencode_models_url: Option<String>,
    pub opencode_model: Option<String>,
    pub opencode_api_key: Option<String>,
}

impl AiEnvDefaults {
    pub(super) fn from_process_env() -> Self {
        Self {
            provider: std::env::var("AI_PROVIDER").ok(),
            opencode_chat_url: std::env::var("OPENCODE_CHAT_URL").ok(),
            opencode_models_url: std::env::var("OPENCODE_MODELS_URL").ok(),
            opencode_model: std::env::var("OPENCODE_MODEL").ok(),
            opencode_api_key: std::env::var("OPENCODE_API_KEY").ok(),
        }
    }
}

/// AI settings resolved at startup: persisted value, then environment, then the
/// built-in default. No `Debug` on purpose: it carries the API key.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ResolvedAiSettings {
    pub provider: AiProvider,
    pub opencode_chat_url: String,
    pub opencode_models_url: String,
    pub opencode_model: String,
    pub opencode_api_key: String,
}

pub(super) fn resolve_ai_settings(
    persisted: Option<&PersistedUiSettings>,
    env: &AiEnvDefaults,
) -> ResolvedAiSettings {
    let provider = persisted
        .and_then(|settings| AiProvider::from_str(&settings.ai_provider))
        .or_else(|| env.provider.as_deref().and_then(AiProvider::from_str))
        .unwrap_or_default();

    ResolvedAiSettings {
        provider,
        opencode_chat_url: first_non_empty([
            persisted.map(|settings| settings.opencode_chat_url.as_str()),
            env.opencode_chat_url.as_deref(),
        ])
        .unwrap_or(OPENCODE_DEFAULT_CHAT_URL)
        .to_string(),
        opencode_models_url: first_non_empty([
            persisted.map(|settings| settings.opencode_models_url.as_str()),
            env.opencode_models_url.as_deref(),
        ])
        .unwrap_or(OPENCODE_DEFAULT_MODELS_URL)
        .to_string(),
        opencode_model: first_non_empty([
            persisted.map(|settings| settings.opencode_model.as_str()),
            env.opencode_model.as_deref(),
        ])
        .unwrap_or_default()
        .to_string(),
        opencode_api_key: first_non_empty([
            persisted.map(|settings| settings.opencode_api_key.as_str()),
            env.opencode_api_key.as_deref(),
        ])
        .unwrap_or_default()
        .to_string(),
    }
}

/// The AI fields of the settings blob, as loaded at startup. Kept so a value the
/// user persisted earlier is preserved when the app autosaves without touching it.
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct PersistedAiFields {
    pub provider: String,
    pub opencode_chat_url: String,
    pub opencode_models_url: String,
    pub opencode_model: String,
    pub opencode_api_key: String,
}

impl PersistedAiFields {
    pub(super) fn from_settings(settings: Option<&PersistedUiSettings>) -> Self {
        settings
            .map(|settings| Self {
                provider: settings.ai_provider.clone(),
                opencode_chat_url: settings.opencode_chat_url.clone(),
                opencode_models_url: settings.opencode_models_url.clone(),
                opencode_model: settings.opencode_model.clone(),
                opencode_api_key: settings.opencode_api_key.clone(),
            })
            .unwrap_or_default()
    }
}

impl std::fmt::Debug for PersistedAiFields {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersistedAiFields")
            .field("provider", &self.provider)
            .field("opencode_chat_url", &self.opencode_chat_url)
            .field("opencode_models_url", &self.opencode_models_url)
            .field("opencode_model", &self.opencode_model)
            .field(
                "opencode_api_key",
                &(!self.opencode_api_key.is_empty()).then_some("<redacted>"),
            )
            .finish()
    }
}

/// The AI fields to write into the settings blob. `current` is what the app is
/// using right now, `baseline` is what startup resolved and `previous` is what
/// the blob already held. Fields still equal to the baseline keep their previous
/// value, so environment configuration never gets frozen into the plaintext file
/// and already persisted values are never dropped by an untouched autosave.
pub(super) fn persisted_ai_fields(
    current: &ResolvedAiSettings,
    baseline: &ResolvedAiSettings,
    previous: &PersistedAiFields,
) -> PersistedAiFields {
    fn merged(current: &str, baseline: &str, previous: &str) -> String {
        if current == baseline {
            previous.to_string()
        } else {
            current.to_string()
        }
    }

    PersistedAiFields {
        provider: if current.provider == baseline.provider {
            previous.provider.clone()
        } else {
            current.provider.as_str().to_string()
        },
        opencode_chat_url: merged(
            &current.opencode_chat_url,
            &baseline.opencode_chat_url,
            &previous.opencode_chat_url,
        ),
        opencode_models_url: merged(
            &current.opencode_models_url,
            &baseline.opencode_models_url,
            &previous.opencode_models_url,
        ),
        opencode_model: merged(
            &current.opencode_model,
            &baseline.opencode_model,
            &previous.opencode_model,
        ),
        opencode_api_key: merged(
            &current.opencode_api_key,
            &baseline.opencode_api_key,
            &previous.opencode_api_key,
        ),
    }
}

/// The model of the selected provider.
pub(super) fn active_model_for<'a>(
    provider: AiProvider,
    ollama_model: &'a str,
    opencode_model: &'a str,
) -> &'a str {
    match provider {
        AiProvider::Ollama => ollama_model,
        AiProvider::OpenCode => opencode_model,
    }
}

/// Seed list for a provider: only its own model, never the other provider's
/// models, so a provider switch cannot leave stale options behind.
pub(super) fn initial_model_options(
    provider: AiProvider,
    ollama_model: &str,
    opencode_model: &str,
) -> Vec<String> {
    let active = active_model_for(provider, ollama_model, opencode_model)
        .trim()
        .to_string();
    if active.is_empty() {
        Vec::new()
    } else {
        vec![active]
    }
}

/// Resolve the Ollama base URL from the plain UI values.
pub(super) fn ollama_base_url(
    host: &str,
    port: &str,
    endpoint_override: &str,
    invalid_message: &str,
) -> Result<String, String> {
    if !endpoint_override.trim().is_empty() {
        let override_url = endpoint_override.trim().trim_end_matches('/');
        return if override_url.starts_with("http://") || override_url.starts_with("https://") {
            Ok(override_url.to_string())
        } else {
            Err(invalid_message.to_string())
        };
    }

    let host = host.trim();
    if host.is_empty() {
        return Err(invalid_message.to_string());
    }

    let port = port
        .trim()
        .parse::<u16>()
        .map_err(|_| invalid_message.to_string())?;
    let scheme = if host.starts_with("http://") || host.starts_with("https://") {
        ""
    } else {
        "http://"
    };

    Ok(format!("{scheme}{host}:{port}"))
}

/// Plain values needed to build the active provider's `SummaryService`.
/// No `Debug` on purpose: it borrows the API key.
#[derive(PartialEq, Eq)]
pub(super) struct AiServiceInput<'a> {
    pub provider: AiProvider,
    pub ollama_host: &'a str,
    pub ollama_port: &'a str,
    pub ollama_endpoint_override: &'a str,
    pub opencode_chat_url: &'a str,
    pub opencode_models_url: &'a str,
    pub opencode_api_key: &'a str,
    pub active_model: &'a str,
    pub invalid_connection_message: &'a str,
}

/// Map plain settings to the service of the selected provider. Ollama keeps the
/// previous host/port/override derivation; OpenCode builds a gateway client with
/// the persisted URLs, model and API key.
pub(super) fn summary_service_for_settings(
    base: &SummaryService,
    input: &AiServiceInput<'_>,
) -> Result<SummaryService, String> {
    match input.provider {
        AiProvider::Ollama => {
            let base_url = ollama_base_url(
                input.ollama_host,
                input.ollama_port,
                input.ollama_endpoint_override,
                input.invalid_connection_message,
            )?;
            Ok(base
                .with_provider(AiProvider::Ollama)
                .with_endpoint(format!("{}/api/chat", base_url.trim_end_matches('/')))
                .with_model(input.active_model.trim().to_string()))
        }
        AiProvider::OpenCode => Ok(SummaryService::from_env_for(AiProvider::OpenCode)
            .with_endpoint(non_empty_or(
                input.opencode_chat_url,
                OPENCODE_DEFAULT_CHAT_URL,
            ))
            .with_models_url(non_empty_or(
                input.opencode_models_url,
                OPENCODE_DEFAULT_MODELS_URL,
            ))
            .with_model(input.active_model.trim().to_string())
            .with_api_token(input.opencode_api_key.trim().to_string())),
    }
}

/// Service used when the UI configuration cannot build one. It always follows
/// the provider selected in the app, never `AI_PROVIDER`: an environment set to
/// `opencode` must not route Ollama-selected transcripts and keys to the gateway.
pub(super) fn fallback_summary_service(provider: AiProvider) -> SummaryService {
    SummaryService::from_env_for(provider)
}

pub(super) fn ollama_settings_from_endpoint(endpoint: &str) -> (String, String, String) {
    let trimmed = endpoint.trim();
    let without_suffix = trimmed.trim_end_matches("/api/chat").trim_end_matches('/');
    let normalized =
        if without_suffix.starts_with("http://") || without_suffix.starts_with("https://") {
            without_suffix.to_string()
        } else {
            format!("http://{without_suffix}")
        };

    if let Ok(url) = url::Url::parse(&normalized) {
        let host = url.host_str().unwrap_or("127.0.0.1").to_string();
        let port = url.port_or_known_default().unwrap_or(11434).to_string();
        let path = url.path();
        if path.is_empty() || path == "/" {
            (host, port, String::new())
        } else {
            (host, port, normalized)
        }
    } else {
        (
            "127.0.0.1".to_string(),
            "11434".to_string(),
            without_suffix.to_string(),
        )
    }
}

pub(super) fn load_persisted_settings(
    storage: &dyn eframe::Storage,
) -> Option<PersistedUiSettings> {
    storage
        .get_string(APP_SETTINGS_KEY)
        .and_then(|value| serde_json::from_str::<PersistedUiSettings>(&value).ok())
}

pub(super) fn save_persisted_settings(
    storage: &mut dyn eframe::Storage,
    settings: &PersistedUiSettings,
) {
    if let Ok(value) = serde_json::to_string(settings) {
        storage.set_string(APP_SETTINGS_KEY, value);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AiEnvDefaults, AiServiceInput, PersistedAiFields, ResolvedAiSettings, active_model_for,
        fallback_summary_service, initial_model_options, ollama_base_url,
        ollama_settings_from_endpoint, persisted_ai_fields, resolve_ai_settings,
        summary_service_for_settings, validate_history_import_path,
    };
    use crate::ai::{
        AiProvider, OPENCODE_DEFAULT_CHAT_URL, OPENCODE_DEFAULT_MODELS_URL, SummaryService,
    };

    /// Blob written by the previous version, without any AI provider field.
    const LEGACY_SETTINGS_JSON: &str = r#"{
        "ui_language": "en",
        "languages": "en,es",
        "model_name": "llama3.1",
        "output_style_index": 2,
        "ollama_host": "127.0.0.1",
        "ollama_port": "11434",
        "ollama_endpoint_override": ""
    }"#;

    const PERSISTED_AI_SETTINGS_JSON: &str = r#"{
        "ui_language": "en",
        "languages": "en,es",
        "model_name": "llama3.1",
        "output_style_index": 0,
        "ollama_host": "127.0.0.1",
        "ollama_port": "11434",
        "ollama_endpoint_override": "",
        "ai_provider": "opencode",
        "opencode_chat_url": "https://persisted.test/chat",
        "opencode_models_url": "https://persisted.test/models",
        "opencode_model": "persisted-model",
        "opencode_api_key": "oc_sk_persisted"
    }"#;

    fn persisted(json: &str) -> super::PersistedUiSettings {
        serde_json::from_str(json).expect("persisted settings fixture must be valid JSON")
    }

    fn env_defaults() -> AiEnvDefaults {
        AiEnvDefaults {
            provider: Some("opencode".to_string()),
            opencode_chat_url: Some("https://env.test/chat".to_string()),
            opencode_models_url: Some("https://env.test/models".to_string()),
            opencode_model: Some("env-model".to_string()),
            opencode_api_key: Some("oc_sk_env".to_string()),
        }
    }

    fn ollama_input<'a>(
        host: &'a str,
        port: &'a str,
        endpoint_override: &'a str,
    ) -> AiServiceInput<'a> {
        AiServiceInput {
            provider: AiProvider::Ollama,
            ollama_host: host,
            ollama_port: port,
            ollama_endpoint_override: endpoint_override,
            opencode_chat_url: "",
            opencode_models_url: "",
            opencode_api_key: "oc_sk_ignored",
            active_model: "llama3.1",
            invalid_connection_message: "invalid-connection",
        }
    }

    fn opencode_input<'a>(api_key: &'a str) -> AiServiceInput<'a> {
        AiServiceInput {
            provider: AiProvider::OpenCode,
            ollama_host: "127.0.0.1",
            ollama_port: "11434",
            ollama_endpoint_override: "",
            opencode_chat_url: "https://gateway.test/openai/v1/chat/completions",
            opencode_models_url: "https://gateway.test/v1/models",
            opencode_api_key: api_key,
            active_model: "opencode/gpt-5",
            invalid_connection_message: "invalid-connection",
        }
    }

    #[test]
    fn persistence_skips_ai_values_that_still_match_the_baseline() {
        // Environment-provided settings must never be frozen into the settings blob.
        let baseline: ResolvedAiSettings = resolve_ai_settings(None, &env_defaults());
        let untouched = baseline.clone();
        assert_eq!(
            persisted_ai_fields(&untouched, &baseline, &PersistedAiFields::default()),
            PersistedAiFields::default(),
            "an untouched environment API key must stay out of the plaintext settings"
        );

        let mut edited = baseline.clone();
        edited.provider = AiProvider::Ollama;
        edited.opencode_api_key = "oc_sk_typed".to_string();
        let fields = persisted_ai_fields(&edited, &baseline, &PersistedAiFields::default());
        assert_eq!(fields.provider, "ollama");
        assert_eq!(fields.opencode_api_key, "oc_sk_typed");
        assert_eq!(fields.opencode_chat_url, "", "an untouched URL stays out");
        assert_eq!(fields.opencode_models_url, "");
        assert_eq!(fields.opencode_model, "");
    }

    #[test]
    fn persistence_keeps_values_the_user_saved_earlier() {
        let saved = persisted(
            r#"{
                "ui_language": "en",
                "languages": "en,es",
                "model_name": "llama3.1",
                "output_style_index": 0,
                "ollama_host": "127.0.0.1",
                "ollama_port": "11434",
                "ollama_endpoint_override": "",
                "ai_provider": "opencode",
                "opencode_chat_url": "https://saved.test/chat",
                "opencode_models_url": "https://saved.test/models",
                "opencode_model": "saved-model",
                "opencode_api_key": "oc_sk_saved"
            }"#,
        );
        let previous = PersistedAiFields::from_settings(Some(&saved));
        let baseline = resolve_ai_settings(Some(&saved), &env_defaults());
        let untouched = baseline.clone();

        assert_eq!(
            persisted_ai_fields(&untouched, &baseline, &previous),
            previous,
            "an untouched autosave must not erase what the user already saved"
        );
    }

    #[test]
    fn legacy_persisted_settings_without_ai_fields_still_deserialize() {
        let settings = persisted(LEGACY_SETTINGS_JSON);
        assert_eq!(settings.model_name, "llama3.1");
        assert_eq!(settings.output_style_index, 2);
        assert_eq!(settings.ai_provider, "");
        assert_eq!(settings.opencode_chat_url, "");
        assert_eq!(settings.opencode_models_url, "");
        assert_eq!(settings.opencode_model, "");
        assert_eq!(settings.opencode_api_key, "");
    }

    #[test]
    fn ai_settings_default_to_ollama_and_gateway_defaults() {
        let resolved = resolve_ai_settings(None, &AiEnvDefaults::default());
        assert_eq!(resolved.provider, AiProvider::Ollama);
        assert_eq!(resolved.opencode_chat_url, OPENCODE_DEFAULT_CHAT_URL);
        assert_eq!(resolved.opencode_models_url, OPENCODE_DEFAULT_MODELS_URL);
        assert_eq!(resolved.opencode_model, "");
        assert_eq!(resolved.opencode_api_key, "");
    }

    #[test]
    fn ai_settings_fall_back_to_environment() {
        let resolved = resolve_ai_settings(None, &env_defaults());
        assert_eq!(resolved.provider, AiProvider::OpenCode);
        assert_eq!(resolved.opencode_chat_url, "https://env.test/chat");
        assert_eq!(resolved.opencode_models_url, "https://env.test/models");
        assert_eq!(resolved.opencode_model, "env-model");
        assert_eq!(resolved.opencode_api_key, "oc_sk_env");
    }

    #[test]
    fn ai_settings_prefer_persisted_values_over_environment() {
        let settings = persisted(PERSISTED_AI_SETTINGS_JSON);
        let resolved = resolve_ai_settings(Some(&settings), &env_defaults());
        assert_eq!(resolved.provider, AiProvider::OpenCode);
        assert_eq!(resolved.opencode_chat_url, "https://persisted.test/chat");
        assert_eq!(
            resolved.opencode_models_url,
            "https://persisted.test/models"
        );
        assert_eq!(resolved.opencode_model, "persisted-model");
        assert_eq!(resolved.opencode_api_key, "oc_sk_persisted");
    }

    #[test]
    fn ai_settings_use_environment_for_empty_persisted_values() {
        let settings = persisted(LEGACY_SETTINGS_JSON);
        let resolved = resolve_ai_settings(Some(&settings), &env_defaults());
        assert_eq!(resolved.provider, AiProvider::OpenCode);
        assert_eq!(resolved.opencode_chat_url, "https://env.test/chat");
        assert_eq!(resolved.opencode_models_url, "https://env.test/models");
        assert_eq!(resolved.opencode_model, "env-model");
        assert_eq!(resolved.opencode_api_key, "oc_sk_env");
    }

    #[test]
    fn ai_settings_ignore_unknown_persisted_provider() {
        let mut settings = persisted(LEGACY_SETTINGS_JSON);
        settings.ai_provider = "gpt-5".to_string();

        let from_env = resolve_ai_settings(Some(&settings), &env_defaults());
        assert_eq!(from_env.provider, AiProvider::OpenCode);

        let without_env = resolve_ai_settings(Some(&settings), &AiEnvDefaults::default());
        assert_eq!(without_env.provider, AiProvider::Ollama);
    }

    #[test]
    fn opencode_settings_map_to_an_opencode_service() {
        let base = SummaryService::from_env_for(AiProvider::Ollama);
        let service =
            summary_service_for_settings(&base, &opencode_input("oc_sk_test")).expect("valid");

        assert_eq!(service.provider(), AiProvider::OpenCode);
        assert_eq!(
            service.endpoint(),
            "https://gateway.test/openai/v1/chat/completions"
        );
        assert_eq!(service.models_url(), "https://gateway.test/v1/models");
        assert_eq!(service.model_name(), "opencode/gpt-5");
        assert!(service.has_api_token());
    }

    #[test]
    fn opencode_settings_with_blank_api_key_clear_the_token() {
        let base = SummaryService::from_env_for(AiProvider::Ollama);
        let service = summary_service_for_settings(&base, &opencode_input("   ")).expect("valid");

        assert!(!service.has_api_token());
    }

    #[test]
    fn opencode_settings_with_blank_urls_use_the_gateway_defaults() {
        let base = SummaryService::from_env_for(AiProvider::Ollama);
        let input = AiServiceInput {
            opencode_chat_url: "  ",
            opencode_models_url: "",
            ..opencode_input("oc_sk_test")
        };
        let service = summary_service_for_settings(&base, &input).expect("valid");

        assert_eq!(service.endpoint(), OPENCODE_DEFAULT_CHAT_URL);
        assert_eq!(service.models_url(), OPENCODE_DEFAULT_MODELS_URL);
    }

    #[test]
    fn ollama_settings_keep_host_port_derivation() {
        let base = SummaryService::from_env_for(AiProvider::OpenCode);
        let service = summary_service_for_settings(&base, &ollama_input("gpu-box", "11434", ""))
            .expect("valid");

        assert_eq!(service.provider(), AiProvider::Ollama);
        assert_eq!(service.endpoint(), "http://gpu-box:11434/api/chat");
        assert_eq!(service.models_url(), "http://gpu-box:11434/api/tags");
        assert_eq!(service.model_name(), "llama3.1");
    }

    #[test]
    fn ollama_settings_use_the_endpoint_override() {
        let base = SummaryService::from_env_for(AiProvider::OpenCode);
        let service = summary_service_for_settings(
            &base,
            &ollama_input("ignored", "9999", "http://host:11434/ollama"),
        )
        .expect("valid");

        assert_eq!(service.endpoint(), "http://host:11434/ollama/api/chat");
        assert_eq!(service.models_url(), "http://host:11434/ollama/api/tags");
    }

    #[test]
    fn ollama_settings_reject_an_invalid_port() {
        let base = SummaryService::from_env_for(AiProvider::Ollama);
        let error = summary_service_for_settings(&base, &ollama_input("host", "nope", ""))
            .expect_err("invalid port must fail");

        assert_eq!(error, "invalid-connection");
    }

    #[test]
    fn ollama_base_url_preserves_the_previous_derivation() {
        assert_eq!(
            ollama_base_url("127.0.0.1", "11434", "", "invalid").unwrap(),
            "http://127.0.0.1:11434"
        );
        assert_eq!(
            ollama_base_url("https://host", "11434", "", "invalid").unwrap(),
            "https://host:11434"
        );
        assert_eq!(
            ollama_base_url("host", "11434", "http://other:1234/ollama/", "invalid").unwrap(),
            "http://other:1234/ollama"
        );
        assert_eq!(
            ollama_base_url("", "11434", "", "invalid").unwrap_err(),
            "invalid"
        );
        assert_eq!(
            ollama_base_url("host", "11434", "ftp://other", "invalid").unwrap_err(),
            "invalid"
        );
    }

    #[test]
    fn active_model_follows_the_selected_provider() {
        assert_eq!(
            active_model_for(AiProvider::Ollama, "llama3.1", "gpt-x"),
            "llama3.1"
        );
        assert_eq!(
            active_model_for(AiProvider::OpenCode, "llama3.1", "gpt-x"),
            "gpt-x"
        );
    }

    #[test]
    fn provider_switch_rebuilds_the_model_list() {
        assert_eq!(
            initial_model_options(AiProvider::Ollama, "llama3.1", "gpt-x"),
            vec!["llama3.1".to_string()]
        );
        assert_eq!(
            initial_model_options(AiProvider::OpenCode, "llama3.1", "gpt-x"),
            vec!["gpt-x".to_string()]
        );
        assert!(initial_model_options(AiProvider::OpenCode, "llama3.1", "   ").is_empty());
    }

    #[test]
    fn validate_history_import_path_rejects_empty() {
        assert!(validate_history_import_path("").is_err());
        assert!(validate_history_import_path("   ").is_err());
    }

    #[test]
    fn validate_history_import_path_accepts_non_empty() {
        assert!(validate_history_import_path("/home/user/history.html").is_ok());
    }

    #[test]
    fn ollama_no_path_derives_host_port() {
        let (host, port, override_url) = ollama_settings_from_endpoint("http://host:11434");
        assert_eq!(host, "host");
        assert_eq!(port, "11434");
        assert_eq!(override_url, "");
    }

    #[test]
    fn ollama_path_prefix_yields_full_override() {
        let (host, port, override_url) = ollama_settings_from_endpoint("http://host:11434/ollama");
        assert_eq!(host, "host");
        assert_eq!(port, "11434");
        assert_eq!(override_url, "http://host:11434/ollama");
    }

    #[test]
    fn ollama_https_preserved_in_override() {
        let (host, port, override_url) = ollama_settings_from_endpoint("https://host:11434/ollama");
        assert_eq!(host, "host");
        assert_eq!(port, "11434");
        assert_eq!(override_url, "https://host:11434/ollama");
    }

    #[test]
    fn ollama_chat_suffix_trimmed() {
        let (host, port, override_url) =
            ollama_settings_from_endpoint("http://host:11434/api/chat");
        assert_eq!(host, "host");
        assert_eq!(port, "11434");
        assert_eq!(override_url, "");
    }

    #[test]
    fn no_production_fallback_uses_the_environment_provider() {
        // The four invalid-configuration fallbacks and the startup service live in
        // GUI code that unit tests cannot reach, so the wiring itself is pinned here.
        let actions = include_str!("actions.rs");
        let state_clone = concat!("(*self.state.", "summary_service).clone()");
        assert!(
            !actions.contains(state_clone),
            "a fallback went back to the environment-resolved state service"
        );
        let app_provider_fallback = concat!("fallback_summary_service(self.", "ai_provider)");
        assert_eq!(
            actions.matches(app_provider_fallback).count(),
            4,
            "the four invalid-configuration fallbacks must follow the selected provider"
        );
        assert!(
            include_str!("../app.rs")
                .contains("SummaryService::from_env_for(ai_settings.provider)"),
            "the startup service must use the resolved provider"
        );
    }

    #[test]
    fn history_load_never_rewrites_the_active_model() {
        // The stored model is provenance, not configuration: applying it would
        // hand an OpenCode model name to an Ollama run (and the reverse).
        let actions = include_str!("actions.rs");
        let load_start = actions
            .find("pub(super) fn load_video_from_db")
            .expect("load_video_from_db must exist");
        let load_end = actions[load_start..]
            .find("\n    }")
            .map(|offset| load_start + offset)
            .expect("load_video_from_db must end");
        let body = &actions[load_start..load_end];
        assert!(
            !body.contains("set_active_model"),
            "loading a history entry must not rewrite the active model"
        );
    }

    #[test]
    fn fallback_follows_the_selected_provider() {
        let ollama = fallback_summary_service(AiProvider::Ollama);
        assert_eq!(ollama.provider(), AiProvider::Ollama);
        assert!(
            !ollama.endpoint().contains("opencode.ai"),
            "unexpected endpoint: {}",
            ollama.endpoint()
        );
        assert!(!ollama.endpoint().contains("/openai/v1/chat/completions"));

        let opencode = fallback_summary_service(AiProvider::OpenCode);
        assert_eq!(opencode.provider(), AiProvider::OpenCode);
        assert!(
            opencode.endpoint().contains("/openai/v1/chat/completions"),
            "unexpected endpoint: {}",
            opencode.endpoint()
        );
        assert!(opencode.models_url().ends_with("/v1/models"));
    }

    #[test]
    fn ollama_mapping_from_an_opencode_base_drops_the_gateway_endpoint() {
        let base = SummaryService::from_env_for(AiProvider::OpenCode)
            .with_api_token("oc_sk_env_probe")
            .with_model("go-model");

        let service = summary_service_for_settings(&base, &ollama_input("gpu-box", "11434", ""))
            .expect("a valid ollama configuration should build");

        assert_eq!(service.provider(), AiProvider::Ollama);
        assert_eq!(service.endpoint(), "http://gpu-box:11434/api/chat");
        assert_eq!(service.models_url(), "http://gpu-box:11434/api/tags");
        assert_eq!(service.model_name(), "llama3.1");
    }
}
