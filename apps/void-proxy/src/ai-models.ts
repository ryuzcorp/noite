import {
  fetchAiUpstream,
  isEmbeddingModelName,
  isImageModelName,
  readJsonBody,
  upstreamErrorResponse,
  upstreamHeaders,
  upstreamUrl,
  UpstreamRedirectError,
} from "./ai-utils.ts";
/**
 * `POST /ai/models`: list the configured OpenAI-compatible upstream's models
 * (`GET {baseUrl}/models`) and map them to the Cloudflare model-list shape
 * Void's `ai.models(params)` returns (`AiModelsSearchObject[]`).
 *
 * The upstream `/models` catalog has no Cloudflare task metadata, so each
 * model's task is inferred from its alias-resolved id: embedding families get
 * `Text Embeddings`, image families get `Text-to-Image`, everything else gets
 * `Text Generation`. The `task` filter matches either the task's display name
 * or its slug (case/punctuation insensitive), and `search`/`source`/`page`/
 * `per_page` are applied as well.
 */
/* oxlint-disable anti-slop/no-runtime-typeof, anti-slop/no-unsafe-dictionary-type, anti-slop/no-unknown-parameters, anti-slop/no-unknown-returns, anti-slop/no-known-value-widening -- untyped-JSON I/O boundary: upstream bodies are untrusted JSON */
import { asString, isRecord, json } from "./auth.ts";
import type { AiSettings } from "./config.ts";
import type { ProxyDeps } from "./env.ts";

interface ModelTask {
  readonly description: string;
  readonly id: string;
  readonly name: string;
}

interface CloudflareModel {
  readonly description: string;
  readonly id: string;
  readonly name: string;
  readonly properties: readonly { property_id: string; value: string }[];
  readonly source: number;
  readonly tags: readonly string[];
  readonly task: ModelTask;
}

const TEXT_TASK: ModelTask = {
  description: "Generates text from prompts and conversations.",
  id: "text-generation",
  name: "Text Generation",
};

const IMAGE_TASK: ModelTask = {
  description: "Generates images from text prompts.",
  id: "text-to-image",
  name: "Text-to-Image",
};

const EMBEDDING_TASK: ModelTask = {
  description: "Generates vector embeddings from text.",
  id: "text-embeddings",
  name: "Text Embeddings",
};

const taskForModel = (id: string): ModelTask => {
  if (isEmbeddingModelName(id)) {
    return EMBEDDING_TASK;
  }

  if (isImageModelName(id) || id.toLowerCase().includes("image")) {
    return IMAGE_TASK;
  }

  return TEXT_TASK;
};

const normalizeTask = (value: string): string =>
  value.toLowerCase().replaceAll(/[^a-z0-9]+/gu, "");

const sourceEntries = (data: unknown): unknown[] | null => {
  if (Array.isArray(data)) {
    return data;
  }

  if (isRecord(data) && Array.isArray(data.data)) {
    return data.data;
  }

  return null;
};

const mapModelEntries = (entries: unknown[]): CloudflareModel[] => {
  const models: CloudflareModel[] = [];

  for (const entry of entries) {
    if (!isRecord(entry)) {
      continue;
    }

    const rawId = asString(entry.id);

    if (!rawId) {
      continue;
    }

    const id = rawId;

    const tags = Array.isArray(entry.tags)
      ? entry.tags.filter((tag): tag is string => typeof tag === "string")
      : [];

    models.push({
      description:
        typeof entry.description === "string" ? entry.description : "",
      id,
      name: typeof entry.name === "string" && entry.name ? entry.name : id,
      properties: [],
      source: 1,
      tags,
      task: taskForModel(id),
    });
  }

  return models;
};

const filterModels = (
  models: CloudflareModel[],
  params: Record<string, unknown>
): CloudflareModel[] => {
  let filtered = models;
  const taskFilter = asString(params.task)?.trim();

  if (taskFilter) {
    const wanted = normalizeTask(taskFilter);

    filtered = filtered.filter(
      (model) =>
        normalizeTask(model.task.name) === wanted ||
        normalizeTask(model.task.id) === wanted
    );
  }

  const search = asString(params.search)?.trim().toLowerCase();

  if (search) {
    filtered = filtered.filter(
      (model) =>
        model.id.toLowerCase().includes(search) ||
        model.name.toLowerCase().includes(search) ||
        model.description.toLowerCase().includes(search)
    );
  }

  const { source } = params;

  if (typeof source === "number") {
    filtered = filtered.filter((model) => model.source === source);
  }

  const page =
    typeof params.page === "number" &&
    Number.isInteger(params.page) &&
    params.page > 0
      ? params.page
      : 1;

  const perPage =
    typeof params.per_page === "number" &&
    Number.isInteger(params.per_page) &&
    params.per_page > 0
      ? params.per_page
      : null;

  if (perPage !== null) {
    const start = (page - 1) * perPage;

    return filtered.slice(start, start + perPage);
  }

  return filtered;
};

export const handleAiModels = async (
  ai: AiSettings,
  body: Record<string, unknown>,
  deps: ProxyDeps
): Promise<Response> => {
  const upstream = deps.fetchUpstream ?? fetch;
  let response: Response;

  try {
    response = await fetchAiUpstream(
      upstream,
      upstreamUrl(ai.baseUrl, "models"),
      {
        headers: upstreamHeaders(ai.apiKey, false),
        method: "GET",
      }
    );
  } catch (error) {
    if (error instanceof UpstreamRedirectError) {
      return error.toResponse();
    }

    throw error;
  }

  if (!response.ok) {
    return upstreamErrorResponse(response);
  }

  const data = await readJsonBody(response);
  const entries = sourceEntries(data);

  if (!entries) {
    return json({ error: "invalid upstream response" }, 502);
  }

  const models = mapModelEntries(entries);
  const params = isRecord(body.inputs) ? body.inputs : {};

  return json(filterModels(models, params));
};
