import { defineHandler } from "void";

interface SeedEnv {
  FILES: R2Bucket;
}

export const GET = defineHandler(async (c) => {
  const env = c.env as SeedEnv;
  const key = new URL(c.req.url).searchParams.get("key") ?? "";
  if (key !== "") {
    const object = await env.FILES.get(key);
    if (object === null) {
      return c.json({ error: "not_found", key }, 404);
    }
    return {
      key,
      size: object.size,
      text: await object.text(),
    };
  }
  const listed = await env.FILES.list({ limit: 20 });
  return {
    objects: listed.objects.map((object) => ({
      key: object.key,
      size: object.size,
      uploaded: object.uploaded,
    })),
  };
});

export const PUT = defineHandler(async (c) => {
  const env = c.env as SeedEnv;
  const key = new URL(c.req.url).searchParams.get("key") ?? "";
  if (key === "") {
    return c.json({ error: "key query parameter is required" }, 400);
  }
  const bytes = await c.req.arrayBuffer();
  await env.FILES.put(key, bytes, {
    httpMetadata: { contentType: c.req.header("content-type") ?? "application/octet-stream" },
  });
  return { key, stored: true, bytes: bytes.byteLength };
});
