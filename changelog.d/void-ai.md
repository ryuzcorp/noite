### Operator action required

- Replace the Void AI operator variables and redeploy: set `NOITE_AI_BASE_URL` (enables AI), optionally `NOITE_AI_API_KEY` (proxy-only) and `NOITE_AI_MODELS` (JSON alias map). Remove `NOITE_VOID_AI_ENABLED`, `NOITE_VOID_AI_MODELS`, `NOITE_VOID_AI_ALLOW_PLAINTEXT` and the per-app `VOID_PROXY_AI_API_KEY` setting; old values are not read. AI endpoints no longer map per model and `http://` is accepted only for loopback bases outside multi tenancy.

### Added

- Void AI compatibility (`void/ai`, `cloudflare.ai` binding): `/ai/run` proxies chat (messages or prompt, streaming, tools, JSON mode), embeddings and image generation to one OpenAI-compatible upstream, translating Workers-AI-style names to `{ response, tool_calls?, usage }` and Workers AI SSE while returning gateway-style names unchanged. `/ai/models` maps upstream models to Cloudflare's model list with task filtering; `/ai/toMarkdown` converts text, Markdown, HTML, CSV and JSON locally and refuses other types.
- Upstream `429` responses map to the `UsageLimit` shape and mid-stream failures end with the terminal `void:error` SSE event. `ai.provider().fetch` keeps app-supplied provider keys.
- Cloudflare manifest `bindings.ai`, `cloudflare.ai.binding` (`bindings.workersAi`) support through a platform-backed `c.env.AI` binding (`run`, `models`, `toMarkdown`) injected by the edge wrapper; discovery and capabilities advertise AI whenever `NOITE_AI_BASE_URL` is set, and disabled AI returns the runtime's canonical capability error.
- Runner `/ai/*` endpoints authenticated by the project bearer for `void dev` on a linked project, forwarding to the same AI proxy handlers without an `aiToken`.

### Changed

- Runner AI config is now a single `NOITE_AI_BASE_URL` / `NOITE_AI_API_KEY` / `NOITE_AI_MODELS` triple instead of the old per-model endpoint map; the upstream key is rendered into the cohosted proxy only and never into app Worker variables.
- Added the [Void AI](/self-hosting/void-ai) documentation page.
