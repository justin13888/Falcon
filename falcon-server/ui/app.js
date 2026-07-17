// Falcon ops UI (docs/server/ops-ui.md): readiness panel, camera grid with
// live HLS playback, detection feed over graphql-transport-ws.
//
// Auth model (ops-ui.md D2): the server is a pure resource server. Under
// dev-noauth everything works with no token; otherwise the operator pastes a
// bearer token (sessionStorage only) that rides the `Authorization` header on
// POST /graphql and the `connection_init` payload on the subscription socket.
"use strict";

const tokenInput = document.getElementById("token");
tokenInput.value = sessionStorage.getItem("falcon-token") || "";
tokenInput.addEventListener("change", () => {
  sessionStorage.setItem("falcon-token", tokenInput.value.trim());
  location.reload();
});
const token = () => sessionStorage.getItem("falcon-token") || "";

async function gql(query, variables) {
  const headers = { "content-type": "application/json" };
  if (token()) headers.authorization = `Bearer ${token()}`;
  const resp = await fetch("/graphql", {
    method: "POST",
    headers,
    body: JSON.stringify({ query, variables }),
  });
  if (resp.status === 401) {
    document.getElementById("auth-state").textContent = "auth required";
    document.getElementById("auth-box").open = true;
    throw new Error("unauthorized: paste a bearer token");
  }
  const body = await resp.json();
  if (body.errors?.length) throw new Error(body.errors[0].message);
  return body.data;
}

// --- readiness panel -------------------------------------------------------
async function pollReadiness() {
  const el = document.getElementById("readiness");
  try {
    const resp = await fetch("/health/ready");
    const body = await resp.json();
    el.replaceChildren(
      ...Object.entries(body.checks).map(([name, status]) => {
        const chip = document.createElement("span");
        chip.className = `check ${status === "ok" ? "ok" : "bad"}`;
        chip.textContent = name;
        if (status !== "ok") chip.title = status;
        return chip;
      }),
    );
  } catch (e) {
    el.innerHTML = `<span class="check bad" title="${e}">unreachable</span>`;
  }
}
pollReadiness();
setInterval(pollReadiness, 5000);

// --- camera grid -----------------------------------------------------------
function attachHls(video, src) {
  if (video.canPlayType("application/vnd.apple.mpegurl")) {
    video.src = src; // Safari native HLS
  } else if (window.Hls && Hls.isSupported()) {
    const hls = new Hls({ liveDurationInfinity: true });
    hls.loadSource(src);
    hls.attachMedia(video);
  }
}

async function loadCameras() {
  const grid = document.getElementById("cameras");
  try {
    const data = await gql(
      "{ cameras { id name state stateDetail } }",
    );
    if (!data.cameras.length) {
      grid.innerHTML = '<p class="dim">no cameras configured</p>';
      return;
    }
    grid.replaceChildren(
      ...data.cameras.map((cam) => {
        const card = document.createElement("div");
        card.className = "camera";
        const video = document.createElement("video");
        video.muted = true;
        video.autoplay = true;
        video.playsInline = true;
        video.controls = true;
        attachHls(video, `/streams/${cam.id}/master.m3u8`);
        const meta = document.createElement("div");
        meta.className = "meta";
        meta.innerHTML =
          `<span class="name"></span>` +
          `<span class="state ${cam.state.toLowerCase()}" title="${cam.stateDetail ?? ""}">${cam.state}</span>`;
        meta.querySelector(".name").textContent = cam.name;
        card.append(video, meta);
        return card;
      }),
    );
  } catch (e) {
    grid.innerHTML = `<p class="error">${e.message}</p>`;
  }
}
loadCameras();

// --- detection feed --------------------------------------------------------
const EVENT_FIELDS = "id cameraId occurredAt label confidence";
const MAX_ROWS = 50;

function renderEvent(evt, prepend) {
  const list = document.getElementById("events");
  const li = document.createElement("li");
  const at = new Date(evt.occurredAt).toLocaleTimeString();
  li.innerHTML =
    `<span class="at">${at}</span><span class="label"></span>` +
    `<span class="conf">${(evt.confidence * 100).toFixed(0)}%</span>` +
    `<span class="dim cam">${evt.cameraId.slice(0, 8)}</span>`;
  li.querySelector(".label").textContent = evt.label;
  if (prepend) list.prepend(li);
  else list.append(li);
  while (list.children.length > MAX_ROWS) list.lastChild.remove();
}

async function loadRecentEvents() {
  try {
    const data = await gql(`{ detectionEvents(limit: 20) { ${EVENT_FIELDS} } }`);
    data.detectionEvents.forEach((evt) => renderEvent(evt, false));
  } catch (e) {
    document.getElementById("events").innerHTML =
      `<li class="error">${e.message}</li>`;
  }
}

// Minimal graphql-transport-ws client: init → ack → subscribe → next*. On any
// close it backs off and reconnects; missed events are recoverable via the
// query above (events are DB rows first, api/graphql.md D4/A2).
function subscribeEvents(attempt = 0) {
  const dot = document.getElementById("live-dot");
  const proto = location.protocol === "https:" ? "wss" : "ws";
  const ws = new WebSocket(`${proto}://${location.host}/graphql`, "graphql-transport-ws");
  ws.onopen = () => {
    const payload = token() ? { Authorization: `Bearer ${token()}` } : {};
    ws.send(JSON.stringify({ type: "connection_init", payload }));
  };
  ws.onmessage = (msg) => {
    const frame = JSON.parse(msg.data);
    if (frame.type === "connection_ack") {
      dot.textContent = "(live)";
      attempt = 0;
      ws.send(JSON.stringify({
        id: "detections",
        type: "subscribe",
        payload: { query: `subscription { detectionEvents { ${EVENT_FIELDS} } }` },
      }));
    } else if (frame.type === "next" && frame.id === "detections") {
      renderEvent(frame.payload.data.detectionEvents, true);
    } else if (frame.type === "ping") {
      ws.send(JSON.stringify({ type: "pong" }));
    }
  };
  ws.onclose = () => {
    dot.textContent = "(disconnected — retrying)";
    setTimeout(() => subscribeEvents(attempt + 1), Math.min(30000, 1000 * 2 ** attempt));
  };
}

loadRecentEvents();
subscribeEvents();
