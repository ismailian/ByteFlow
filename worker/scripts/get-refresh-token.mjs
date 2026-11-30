// One-off: sign in with Google and print a refresh token for the Worker.
// Usage: node scripts/get-refresh-token.mjs <client-id> <client-secret>
// Same installed-app flow as ByteFlow (PKCE + loopback redirect).
import { createServer } from "node:http";
import { createHash, randomBytes } from "node:crypto";

const [clientId, clientSecret] = process.argv.slice(2);
if (!clientId || !clientSecret) {
  console.error("Usage: node scripts/get-refresh-token.mjs <client-id> <client-secret>");
  process.exit(1);
}

const verifier = randomBytes(32).toString("base64url");
const challenge = createHash("sha256").update(verifier).digest("base64url");
const state = randomBytes(16).toString("hex");

const server = createServer(async (req, res) => {
  const url = new URL(req.url, "http://127.0.0.1");
  const code = url.searchParams.get("code");
  if (!code || url.searchParams.get("state") !== state) {
    res.writeHead(400).end("Sign-in failed or was cancelled.");
    return;
  }
  const r = await fetch("https://oauth2.googleapis.com/token", {
    method: "POST",
    body: new URLSearchParams({
      code,
      client_id: clientId,
      client_secret: clientSecret,
      code_verifier: verifier,
      redirect_uri: redirect,
      grant_type: "authorization_code",
    }),
  });
  const body = await r.json();
  res.writeHead(200, { "content-type": "text/plain" }).end(body.refresh_token ? "Done. You can close this tab." : "No refresh token returned; see the terminal.");
  if (body.refresh_token) {
    console.log("\nRefresh token (store it with `npx wrangler secret put GOOGLE_REFRESH_TOKEN`):\n");
    console.log(body.refresh_token);
  } else {
    console.error("Token exchange failed:", body);
  }
  server.close();
});

let redirect;
server.listen(0, "127.0.0.1", () => {
  redirect = `http://127.0.0.1:${server.address().port}`;
  const auth = new URLSearchParams({
    client_id: clientId,
    redirect_uri: redirect,
    response_type: "code",
    scope: "https://www.googleapis.com/auth/drive",
    access_type: "offline",
    prompt: "consent",
    code_challenge: challenge,
    code_challenge_method: "S256",
    state,
  });
  console.log(`Open this link and sign in:\n\nhttps://accounts.google.com/o/oauth2/v2/auth?${auth}`);
});
