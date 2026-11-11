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

**L7** Cierre de slices:
- `b8665e5` C2 = T4+T5+T6+T7 (`src/app.rs`, `src/app/actions.rs`, `src/app/render_main.rs`, `src/ui/i18n.rs`, `README.md`, más el retiro de los `allow(dead_code)` temporales en `src/ai.rs`).
- Total del feature (`ed57519..b8665e5`): 10 archivos, +1961/−283. Dos slices de comportamiento: C1 (transporte/proveedor, 819 líneas) y C2 (estado/UI/i18n/docs, ~1100 líneas). Se dejan así porque cada uno es una unidad coherente con sus tests; partirlas crearía código sin cobertura. Para el PR esto excede el tamaño de revisión cómodo: evaluar PR encadenado si el humano quiere partirlo.
- Checks al cerrar C2: `cargo fmt --all` ok, `cargo clippy --all-targets --all-features -- -D warnings` ok, `cargo test --all-targets --all-features` 73 passed / 0 failed.

**L8** Verificación independiente (Risk: item 2) y corrección del bloqueante F1:
- El verificador dio `fail` en C2: cuando la configuración de la UI falla, los cuatro fallbacks (`análisis`, `chat`, `reproceso`, `auto-proceso`) clonaban `state.summary_service`, armado con `from_env()`. Con `AI_PROVIDER=opencode` en el entorno y Ollama elegido en la UI, el transcript, el modelo y la API key iban al gateway mientras la UI mostraba Ollama. Fuga real de credencial.
- Corrección (commit siguiente a `b8665e5`): el servicio inicial se arma con `from_env_for(proveedor resuelto)` y `fallback_summary_service(provider)` es la única fuente de los cuatro fallbacks; `from_env`/`from_lookup`/`resolve_provider` quedan como lectores solo-de-test porque la resolución de proveedor vive en la capa de app.
- Tests de regresión agregados: fallback sigue al proveedor elegido, mapeo Ollama desde una base OpenCode descarta endpoint/modelo del gateway, rechazo de tokens con CRLF inyectado, el token nunca aparece en `Debug`/status/error, y el request OpenCode lleva realmente `Authorization`, `x-opencode-session` y el User-Agent propio con la forma documentada.
- Advisories no bloqueantes del verificador, aceptados y no accionados: (A-1) el texto de error para cuerpo malformado cambia de `reqwest` a `serde` (mismo fallback, misma clasificación de retry); (A-2) un body de `/models` con otra forma da lista vacía sin error; (A-3) una key con caracteres no gráficos se omite en silencio y el gateway responde 401.

**L9** Cierre:
- Re-verificación independiente del fix: `pass-with-unverified`. F1 cerrado en `src/app/actions.rs:389,878,1504,1612` y `src/app.rs:302`; inventario completo de las construcciones de `SummaryService` en producción, todas con proveedor explícito o el resuelto por la app.
- Guardas agregadas en `efd0caa`: un servicio Ollama que todavía retiene el token no manda `Authorization`, `x-opencode-session` ni User-Agent; y el cableado de GUI (los cuatro fallbacks + servicio inicial) queda fijado porque no es alcanzable desde tests unitarios.
- Checks finales: `cargo fmt` ok, `cargo clippy --all-targets --all-features -- -D warnings` ok, `cargo test --all-targets --all-features` 81 passed / 0 failed, `cargo build --release` ok.
- Assess nativo (RDD on) sobre `ed57519..HEAD`: `reviewDue=false` (`under_budget`) aun después de escalar Task Size item 2 (security); el plan nativo no pide revisión para este candidato. La verificación independiente que sí corresponde por item 2 está hecha (dos pasadas).
- No verificado (sin key real ni red): que el gateway acepte el `Bearer`, que `/v1/models` devuelva `data[].id`, y que `response_format` json_object se honre en los modelos de Go. En caso de rechazo, el error es visible (401/403/404 → fallback extractivo con el status en el texto) y el token nunca aparece en ese texto.
- Entrega: la rama `feat/opencode-provider` queda lista con 5 commits (`5c33106`, `c63bb28`, `b8665e5`, `4904450`, `efd0caa`). Push, PR y merge son decisión del humano.

**L10** Cadena de review nativa por slices (RDD on, tras `lens_context_budget_exceeded` con el candidato completo):
- El proveedor fija la base del candidato; el primer intento con todo el feature (`ad7aaca..596f00d`, 16 paths) excedió el budget de contexto del revisor y no creó autoridad.
- Slice 1 (`5c33106` + commits locales previos): aprobado y burn (`review-f8bf1282c33ae9b0`). Corrección aplicada: `7a1c475` SOCKS5 con `Proxy::all` (hallazgo CRITICAL real) y `Duration` importado de `std` (el BLOCKER era falso: el import existía en la línea 10).
- Slice 2 (`2e21532`, core IA, 4 lentes): aprobado y burn (`review-127b22e97a79d01f`). Advisory: `R3-EMPTY-OPENCODE-URLS` refutado, más 7 findings informativos.
- Slice 3 (`2401f47`, app/UI/i18n/docs): refuter marcó `R3-ENV-PERSIST` (CRITICAL, real): el autosave copiaba a disco el proveedor/URLs/modelo/key resueltos del entorno. Primera corrección rechazada por el validador (borraba valores ya persistidos por el usuario); versión final en `8579411` con `PersistedAiFields` + dos tests. La lineage quedó `escalated` y el proveedor pide un `review recover` auditado hacia `review-369bb62d797f8d78` antes de re-revisar el candidato corregido.
- Pendiente de review: `361c1df` (fallback al proveedor elegido), `a6158dc` (guardas), `cd16654` (docs).
- Checks al cerrar este tramo: 83 tests verdes, `clippy -D warnings` y `fmt --check` limpios.

**L11** Cierre de la cadena de review:
- La lineage escalada del slice 3 fue reemplazada por una lineage fresca (`review-817012df8a8cab0d`) sobre la base aprobada del slice 1: 9 paths, 2660 líneas, 3 lentes (risk, resilience, reliability).
- El refuter marcó `R3-001` (CRITICAL, real): cargar un video del historial hacía `set_active_model(entry.model_name)`, y como la fila no guarda con qué proveedor se generó, abrir un video hecho con OpenCode pisaba el modelo de Ollama (y al revés). Corregido en `68b90ba`: el modelo guardado queda como procedencia para el encabezado del resultado, no como configuración. Validador: aprobado.
- **Aprobado y burn** (`review-817012df8a8cab0d`). Advisories informativos, no bloqueantes: `R1-001` (`src/app/actions.rs:2271-2281`), `R3-002` (`src/ai.rs:1234-1241`), `R4-001` (`src/ai.rs:549`), `R4-002` (`src/ai.rs:806-814`), `R4-003` (`src/ai.rs:700-704`). Quedan como trabajo posterior, no reabren este candidato.
- Hallazgos totales de la cadena: 3 reales corregidos (SOCKS5/HTTPS, autosave congelando el entorno, historial pisando el modelo), 1 falso (BLOCKER de `Duration`), 12 advisories informativos.
- Checks finales: `fmt --check` ok, `clippy -D warnings` ok, `cargo test --all-targets --all-features` 84 passed / 0 failed, `cargo build --release` ok. Punta de rama: `68b90ba`.
- Pendiente y no verificado: comportamiento contra el gateway real de OpenCode Go (sin key ni red en este entorno).

**L12** Disposición del humano sobre el review de este candidato:
- Tras dos pasadas que terminaron en `escalated` + `native_stop_required` (`review-b2d60899859e160a`, `review-efffcac160d1d601`), el humano eligió **dejar el candidato sin revisar y desactivar el switch de review para este clon**.
- No se inicia ninguna transacción nueva sobre este árbol. Las lineages escaladas quedan como informativas; no hay autoridad creada ni pendiente de quemar.
- El `disable` no se pudo ejecutar desde esta sesión: el binario `gentle-ai` no está instalado ni en PATH (`~/.local/bin`, `~/.cargo/bin`, `~/.gentle-shell`, `/usr/local/bin`, `/opt`). Queda a cargo del humano: `gentle-ai review mode disable --scope clone`.
- Mientras el switch siga en `on`, el harness seguirá recordando candidatos sin revisar; esa disposición humana es la respuesta y no se reabre el review.
- Evidencia del tramo sin review: verificación independiente (2 pasadas), 94 tests verdes, `clippy -D warnings` y `fmt --check` limpios, `cargo build --release` ok, binario instalado y probado contra el gateway (descubrimiento de 30 modelos).
- Hallazgos informativos que quedaron sin corregir por falta de texto del proveedor: `R2-001` (`src/ai.rs:843-848`, `README.md:71-72`, `odd/tasks/opencode-provider.md:105-112`), `R2-002` (escalado por causalidad desconocida), `R4-001` (`src/ai.rs:1016-1023`, `src/ai.rs:445`).
