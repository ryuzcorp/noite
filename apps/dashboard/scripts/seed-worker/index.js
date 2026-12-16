export default {
  async fetch(request) {
    const url = new URL(request.url);
    console.log("request", request.method, url.pathname);
    if (url.pathname === "/api/health") {
      return Response.json({ ok: true, service: "__APP_SLUG__", time: new Date().toISOString() });
    }
    if (url.pathname === "/api/boom") {
      throw new Error("docs renderer: template compilation failed");
    }
    if (url.pathname === "/") {
      return new Response("<!doctype html><html><body><h1>Acme Docs</h1></body></html>", {
        headers: { "content-type": "text/html; charset=utf-8" },
      });
    }
    return Response.json({ service: "__APP_SLUG__", path: url.pathname });
  },
};
