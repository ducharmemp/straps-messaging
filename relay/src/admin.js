"use strict";

const el = id => document.getElementById(id);
const keys = ["pair", "direction", "id", "send_sha256", "receive_sha256"];
const directions = ["editor-to-app", "app-to-editor"];
let reviewed = null;

function resetReview() {
  reviewed = null;
  el("confirmation").hidden = true;
  el("records").replaceChildren();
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
  if (!response.ok) throw Error();
  return response.json();
}

function ceremony(button, operation) {
  el(button).addEventListener("click", async () => {
    el("controls").disabled = true;
    el("status").textContent = "Waiting for verification…";
    try {
      el("status").textContent = await operation();
    } catch {
      el("status").textContent = "Operation did not complete. Check the relay state before retrying.";
    } finally {
      el("controls").disabled = false;
    }
  });
}

ceremony("pair", async () => {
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

el("routes").addEventListener("input", resetReview);
el("cancel").addEventListener("click", () => { resetReview(); el("status").textContent = "Review canceled."; });
el("review").addEventListener("click", () => {
  resetReview();
  const input = el("routes").value;
  el("routes").value = "";
  try {
    const routes = parseRoutes(input);
    for (const route of routes) {
      const list = document.createElement("dl");
      for (const key of keys) {
        const term = document.createElement("dt");
        term.textContent = key;
        const value = document.createElement("dd");
        for (const part of route[key].match(/.{1,16}/g)) value.append(part, document.createElement("wbr"));
        list.append(term, value);
      }
      el("records").append(list);
    }
    reviewed = JSON.stringify(routes);
    el("status").textContent = "Review both routes below.";
    el("confirmation").hidden = false;
  } catch {
    el("status").textContent = "Expected exactly two matching relay routes with distinct token digests.";
  }
});

ceremony("approve", async () => {
  const routes = reviewed;
  if (!routes) throw Error();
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
if (!window.isSecureContext || typeof window.PublicKeyCredential?.parseCreationOptionsFromJSON !== "function" ||
    typeof window.PublicKeyCredential?.parseRequestOptionsFromJSON !== "function" || !PublicKeyCredential.prototype.toJSON) {
  el("controls").disabled = true;
  el("status").textContent = "Use a current passkey-capable browser over HTTPS.";
}
