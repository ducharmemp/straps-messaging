"use strict";

const el = id => document.getElementById(id);
const keys = ["pair", "direction", "id", "send_sha256", "receive_sha256"];
const directions = ["editor-to-app", "app-to-editor"];
const crockford = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
let reviewed = null;
let expected = null;
let checked = false;
let busy = false;

function resetReview() {
  reviewed = null;
  expected = null;
  checked = false;
  el("confirmation").hidden = true;
  el("paste").hidden = false;
  el("records").replaceChildren();
  el("check").value = "";
  el("approve").disabled = true;
}

async function approvalCheck(text) {
  const bytes = new Uint8Array(await crypto.subtle.digest("SHA-256", new TextEncoder().encode("straps-pair-v1 routes" + text)));
  let value = 0n;
  for (const byte of bytes.slice(0, 8)) value = value << 8n | BigInt(byte);
  value >>= 4n;
  let out = "";
  for (let i = 0; i < 12; i++) out += crockford[Number(value >> BigInt(55 - 5 * i) & 31n)];
  return out;
}

function base64url(text) {
  if (!/^[A-Za-z0-9_-]*$/.test(text)) throw Error();
  const binary = atob(text.replaceAll("-", "+").replaceAll("_", "/") + "=".repeat((4 - text.length % 4) % 4));
  if (btoa(binary).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/, "") !== text) throw Error();
  return new TextDecoder("utf-8", {fatal: true}).decode(Uint8Array.from(binary, c => c.charCodeAt(0)));
}

function prefill() {
  if (busy) return;
  const hash = location.hash;
  if (hash) history.replaceState(null, "", location.pathname + location.search);
  resetReview();
  if (hash.length <= 1) return;
  try {
    const match = /^#routes=([A-Za-z0-9_-]+)$/.exec(hash);
    if (!match) throw Error();
    const input = base64url(match[1]);
    parseRoutes(input);
    el("routes").value = "";
    showReview(input);
    el("paste").hidden = true;
    el("status").textContent = "Routes loaded from the approval link. Paste the check value the Straps Messages app copied, or type it from the app.";
    el("check").focus();
  } catch {
    el("routes").value = "";
    el("status").textContent = "The approval link is malformed. Select Approve on relay in the Straps Messages app again.";
  }
}

function parseRoutes(input) {
  const routes = JSON.parse(input);
  if (!Array.isArray(routes) || routes.length !== 2) throw Error();
  for (const route of routes) {
    if (!route || Object.keys(route).length !== keys.length || !keys.every(k => Object.hasOwn(route, k))) throw Error();
    for (const key of ["id", "pair", "send_sha256", "receive_sha256"]) {
      const value = route[key];
      if (typeof value !== "string" || value.length !== (key.endsWith("sha256") ? 64 : 32) || /[^0-9a-f]/.test(value)) throw Error();
    }
  }
  if (routes[0].pair !== routes[1].pair || routes[0].id === routes[1].id ||
      !directions.every(d => routes.some(r => r.direction === d)) ||
      new Set(routes.flatMap(r => [r.send_sha256, r.receive_sha256])).size !== 4) throw Error();
  return directions.map(d => Object.fromEntries(keys.map(k => [k, routes.find(r => r.direction === d)[k]])));
}

async function post(path, body) {
  const response = await fetch(`/admin/${path}`, {
    method: "POST", mode: "same-origin", redirect: "error", credentials: "omit", cache: "no-store", referrerPolicy: "origin",
    headers: {"Content-Type": "application/json"}, body: JSON.stringify(body)
  });
  if (!response.ok) throw Object.assign(Error(), {status: response.status});
  return response.json();
}

function ceremony(button, failure, operation) {
  el(button).addEventListener("click", async () => {
    busy = true;
    el("controls").disabled = true;
    el("status").textContent = "Waiting for verification\u2026";
    try {
      el("status").textContent = await operation();
    } catch (error) {
      el("status").textContent = typeof failure === "function" ? failure(error.status) : failure;
    } finally {
      busy = false;
      el("controls").disabled = false;
      if (location.hash) prefill();
    }
  });
}

ceremony("pair", "Enrollment did not complete. Run sudo straps-relay start-pair on the relay host for a new code, then try again.", async () => {
  const code = el("code").value;
  el("code").value = "";
  if (!/^\d{9}$/.test(code)) throw Error();
  const {id, options} = await post("pair/start", {code});
  const publicKey = PublicKeyCredential.parseCreationOptionsFromJSON(options.publicKey);
  publicKey.authenticatorSelection = {...publicKey.authenticatorSelection, userVerification: "required"};
  const credential = await navigator.credentials.create({publicKey});
  await post("pair/finish", {id, credential: credential.toJSON()});
  return "Approver enrolled.";
});

el("routes").addEventListener("input", () => { resetReview(); });
el("cancel").addEventListener("click", () => { resetReview(); el("status").textContent = "Review canceled."; });
function chunked(cell, text) {
  cell.replaceChildren();
  for (const part of text.match(/.{1,16}/g)) cell.append(part, document.createElement("wbr"));
}

function showReview(input) {
  resetReview();
  try {
    const routes = parseRoutes(input);
    for (const route of routes) {
      const list = document.createElement("dl");
      for (const key of keys) {
        const term = document.createElement("dt");
        term.textContent = key;
        const value = document.createElement("dd");
        if (key === "pair") {
          value.className = "pair";
          value.dataset.value = route[key];
          value.textContent = "hidden until the check value matches";
        } else {
          chunked(value, route[key]);
        }
        list.append(term, value);
      }
      el("records").append(list);
    }
    reviewed = JSON.stringify(routes);
    const current = reviewed;
    approvalCheck(current).then(value => { if (reviewed === current) expected = value; });
    el("status").textContent = "Paste or type the check value, then review both routes below.";
    el("confirmation").hidden = false;
  } catch {
    el("status").textContent = "Expected exactly two matching relay routes with distinct token digests.";
  }
}

async function verifyCheck() {
  const current = reviewed;
  if (!current) return;
  const value = expected ?? await approvalCheck(current);
  if (reviewed !== current) return;
  const typed = el("check").value.toUpperCase().replace(/[-\s]/g, "").replace(/O/g, "0").replace(/[IL]/g, "1");
  checked = typed === value;
  if (checked) el("status").textContent = "The check value matches. Approve only if the pair ID equals the one the Straps Messages app and the machine show.";
  else if (typed.length >= value.length) el("status").textContent = "This check value does not match these routes. Retype the value the Straps Messages app shows. If it still differs, select Cancel review and do not approve.";
  for (const cell of el("records").querySelectorAll("dd.pair")) {
    if (checked) chunked(cell, cell.dataset.value);
    else cell.textContent = "hidden until the check value matches";
  }
  el("approve").disabled = !checked;
}

el("review").addEventListener("click", () => {
  const input = el("routes").value;
  el("routes").value = "";
  showReview(input);
});
el("check").addEventListener("input", verifyCheck);

const approvalFailures = {
  409: "Approval did not complete and the review was cleared. The relay refused these routes: it holds different routes for this pair, a route ID belongs to another pair, or the relay is at its pair limit. Retrying the same routes fails the same way; create a new pair, or ask the relay operator about the limit.",
  429: "Approval did not complete and the review was cleared. Too many approvals are in progress; wait two minutes, then open the routes again.",
  503: "Approval did not complete and the review was cleared. The relay storage is unavailable; wait, then open the routes again."
};
ceremony("approve", status => approvalFailures[status] ?? "Approval did not complete and the review was cleared. Check that this phone has an enrolled approver passkey, then open the routes again: select Approve on relay in the Straps Messages app, or paste the route records.", async () => {
  const routes = reviewed;
  if (!routes || !checked) throw Error();
  try {
    const {id, options} = await post("approve/start", {routes});
    const publicKey = PublicKeyCredential.parseRequestOptionsFromJSON(options.publicKey);
    publicKey.userVerification = "required";
    const credential = await navigator.credentials.get({publicKey});
    const {pair} = await post("approve/finish", {id, credential: credential.toJSON()});
    if (pair !== JSON.parse(routes)[0].pair) throw Error();
    return `Approved pair ${pair}.`;
  } finally {
    resetReview();
  }
});

window.addEventListener("pagehide", () => {
  el("code").value = el("routes").value = el("status").textContent = "";
  resetReview();
});
window.addEventListener("hashchange", prefill);
prefill();
if (!window.isSecureContext || typeof window.PublicKeyCredential?.parseCreationOptionsFromJSON !== "function" ||
    typeof window.PublicKeyCredential?.parseRequestOptionsFromJSON !== "function" || !PublicKeyCredential.prototype.toJSON) {
  el("controls").disabled = true;
  el("status").textContent = "Use a current passkey-capable browser over HTTPS.";
}
