import assert from "node:assert/strict";
import policy from "../../config/security-headers.json" with { type: "json" };

const nginx = "http://127.0.0.1:18080";
const workers = "http://127.0.0.1:8787";

async function get(origin: string, path: string, https = true) {
  const response = await fetch(origin + path, {
    headers: origin === nginx && https ? { "X-Forwarded-Proto": "https" } : {},
    redirect: "error",
    signal: AbortSignal.timeout(10000),
  });
  assert.equal(response.status, 200, origin + path);
  return response;
}

async function check(path: string, expectedCache: string, workerPath = path) {
  const responses = await Promise.all([
    get(nginx, path),
    get(workers, workerPath),
  ]);
  for (const { headers, url } of responses) {
    for (const [name, value] of Object.entries(policy)) {
      assert.equal(headers.get(name), value, `${url} ${name}`);
    }
    // nginx's expires directive adds a separate Cache-Control field.
    const directives = headers
      .get("cache-control")
      ?.split(",")
      .map((s) => s.trim())
      .sort();
    assert.deepEqual(
      directives,
      expectedCache.split(",").sort(),
      `${url} Cache-Control`,
    );
  }
  console.log("OK", path, workerPath);
  return responses;
}

const roots = await check("/", "no-store");
const documents = await Promise.all(roots.map((r) => r.text()));
for (const path of ["/users/abc", "/groups/abc", "/settings"]) {
  const responses = await check(path, "no-store");
  for (const [i, res] of responses.entries()) {
    assert.equal(await res.text(), documents[i], `${res.url} SPA fallback`);
  }
}
for (const icon of ["/favicon.svg", "/favicon.ico", "/apple-touch-icon.png"]) {
  for (const res of await check(icon, "no-cache")) {
    assert.match(res.headers.get("content-type") ?? "", /^image\//);
    await res.body?.cancel();
  }
}
// Discover each build's hashes independently (Docker and runner may differ).
for (const ext of ["js", "css"]) {
  const paths = documents.map((html) => {
    const path = html.match(
      new RegExp(`(?:src|href)="(/assets/[^"]+\\.${ext})"`),
    )?.[1];
    assert.ok(path, `missing ${ext} bundle`);
    return path;
  });
  for (const res of await check(
    paths[0],
    "public,max-age=31536000,immutable",
    paths[1],
  )) {
    assert.match(
      res.headers.get("content-type") ?? "",
      ext === "js" ? /javascript/ : /text\/css/,
    );
    await res.body?.cancel();
  }
}
const plain = await get(nginx, "/", false);
assert.equal(
  plain.headers.get("Strict-Transport-Security"),
  null,
  "HTTP must omit HSTS",
);
await plain.body?.cancel();
