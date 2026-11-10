# Feat: opencode provider (OpenCode Go alongside Ollama)

`cliptube-ai` (Rust + egui). Add a selectable second AI backend: OpenCode Go (OpenAI-compatible chat completions) with a persisted API key, without regressing the existing local Ollama path.
Branch `feat/opencode-provider`. Owner: parent orchestrator; workers read this file until `## Log`.

## Specs

**S1 — OpenCode as a selectable provider, Go plan.**
Pedido textual: "quiero actualizar a utilizar igual la conexion de opencode" y "es una cuenta go, lee La documentación oficial en el sitio".
Contrato oficial (ver L3): base `https://opencode.ai/inference/go`, chat `POST /openai/v1/chat/completions`, modelos `GET /v1/models`, auth `Authorization: Bearer <api key>`.

**S2 — Guardar el token de API.**
Pedido textual: "Intenta que guardemos el token de la API para ver".
- Campo de API key en la UI, enmascarado, persistido en la configuración de la app.
- `OPENCODE_API_KEY` del entorno como fallback y valor inicial del campo.
- El hint avisa que la clave queda en texto plano en el storage local de la app.
- El token nunca aparece en logs, en la base de videos ni en el texto compartido.

**S3 — Descubrir los modelos ofrecidos.**
Pedido textual: "y habría que ver qué modelo ofrece, etc."
- `GET https://opencode.ai/inference/go/v1/models` (override: `OPENCODE_MODELS_URL`), parsear `data[].id`, ordenar, deduplicar y poblar el selector de modelos.

**S4 — Selector de proveedor en la UI + default por entorno.**
Pedido textual: "Selector en la UI + default por env".
- `AI_PROVIDER=ollama|opencode` define el default al arrancar; la elección hecha en la UI se recuerda en settings.

**S5 — Requisitos de cliente Go exigidos por la documentación.**
- `x-opencode-session: ses_<id estable>` por proceso/conversación, y `User-Agent: cliptube-ai/<version>`.

**S6 — Ollama no regresiona.**
- Mismos env vars (`OLLAMA_CHAT_URL`, `OLLAMA_HOST`, `OLLAMA_PORT`, `OLLAMA_MODEL`, `OLLAMA_CHUNK_SIZE`, `OLLAMA_MAX_CHUNKS`, `MAX_TRANSCRIPT_CHARS_FOR_AI`), mismo `/api/chat`, mismo `/api/tags`, mismo fallback local cuando la IA falla.

**S7 — Fuera de alcance (decidido, no pedido).**
- No hay migración de esquema: la columna `videos.ollama_endpoint` sigue guardando el endpoint efectivo del proveedor usado. Queda como limitación documentada.

## Tasks

| ID | Spec | Route | Commit |
| --- | --- | --- | --- |
| T1 | S1, S5, S6 | Proveedor en la capa IA (`src/ai.rs`): enum, headers, payload/response OpenAI-compatible, fetch de modelos provider-aware | C1 |
| T2 | S1, S4, S6 | Validación de entorno (`src/config.rs`): `AI_PROVIDER`, `OPENCODE_*` | C1 |
| T3 | S1, S2, S3, S5 | Tests de T1/T2 (payloads, headers, URLs de modelos, validación) | C1 |
| T4 | S4, S2, S3 | Estado y persistencia (`src/app.rs`, `src/app/actions.rs`): campos, `PersistedUiSettings`, servicio por proveedor, refresco de modelos | C2 |
| T5 | S4, S2, S3 | UI (`src/app/render_main.rs`): selector de proveedor, campos condicionales, API key enmascarada, selector de modelos | C2 |
| T6 | S4, S2 | i18n (`src/ui/i18n.rs`): claves nuevas en los 10 locales + textos que hoy dicen "Ollama" | C2 |
| T7 | S1, S2 | Docs: `README.md` (en/es/pt) con las env vars nuevas y la nota de uso de Go | C2 |

## Log

**L1** (pedido original, textual): "quiero actualizar a utilizar igual la conexion de opencode"
Respuestas del humano que fijan el alcance:
- "es una cuenta go, lee La documentación oficial en el sitio"
- "Intenta que guardemos el token de la API para ver, y habría que ver qué modelo ofrece, etc."
- "Selector en la UI + default por env"

**L2** Evidencia del repo (exploración, `gentle-ai-explore`): `SummaryService` (`src/ai.rs:85-133`) solo conoce Ollama; sin header `Authorization` en ningún lado (`src/ai.rs:343-391`); `list_models` deriva `/api/tags` (`:156-175`); settings persistidos en el blob JSON de eframe (`src/app.rs:33-59`), sin storage de secretos; 10 locales en `src/ui/i18n.rs`; CI exige `cargo fmt --check`, `clippy -D warnings` y `cargo test --all-targets --all-features` (`.github/workflows/ci.yml:25-33`).

**L3** Evidencia de documentación oficial de OpenCode (consultada para este feature):
- Plan Go: base `https://opencode.ai/inference/go`; chat completions `POST /openai/v1/chat/completions`; modelos `GET /v1/models`; auth con API key del Console (`oc_sk_...`).
- "Every API serves every paid and Go text model": chat completions sirve a todos los modelos de texto de Go.
- Cliente Go debe: mandar tráfico de agente, identificarse con user agent propio y mandar `x-opencode-session` estable.

**L4** Riesgo declarado al humano: Go está pensado para tráfico de coding agents y el tráfico se monitorea por abuso. Resumir transcripciones de YouTube con la suscripción Go es decisión de la cuenta del usuario; la app se identifica con su propio user agent y no finge ser OpenCode.

**L5** Decisiones de implementación tomadas por el orquestador (sin consulta adicional):
- Nombre del proveedor en código y UI: `opencode` / "OpenCode Go".
- `AI_PROVIDER` (no `CLIPTUBE_*`) para alinear con la convención de la doc oficial.
- Token persistido en el blob de settings existente (no hay keyring en el crate); env como fallback.
- Env vars nuevas: `AI_PROVIDER`, `OPENCODE_CHAT_URL`, `OPENCODE_MODELS_URL`, `OPENCODE_MODEL`, `OPENCODE_API_KEY`.
- Sin cambios de esquema SQLite (ver S7).

**L6** Corte de slices y commits:
- `5c33106` `fix(clippy): replace single-element loop in api key extraction` — lint preexistente (`src/transcript_helpers.rs`), sin cambios de comportamiento; destraba el gate de CI en este toolchain.
- `c63bb28` C1 = T1+T2+T3 (819 líneas autoradas: `src/ai.rs`, `src/ai/prompts.rs`, `src/config.rs`).
- C2 = T4+T5+T6+T7 (estado, persistencia, UI, i18n, docs) va en un commit aparte.
- Justificación del slice grande: C1 es una sola unidad de comportamiento (proveedor en la capa IA) con sus 24 tests; partirla dejaría código sin cobertura o tests sin comportamiento. C1 toca credenciales (Risk: item 2) y por eso se revisa solo.
- La rama hereda 8 commits locales previos por delante de `origin/master`, ajenos a este feature.
