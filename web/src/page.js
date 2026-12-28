import { story } from "./story.js";
import { openRecording, startTwin } from "./twin.js";

/** The furthest the handle goes, in percent. */
const MOST = 70;
/** How long the price takes to fall. style.css has the same. */
const FALL_MS = matchMedia("(prefers-reduced-motion: reduce)").matches ? 0 : 600;
/** The page says that it is working when an answer takes longer than this. */
const SLOW_MS = 400;

const $ = (id) => document.getElementById(id);
const [handle, track, main, undo] = ["handle", "track", "main-button", "undo"].map($);
const stops = [...document.querySelectorAll("#stops button")];

let twin = null;
let recorded = false;
/** The loan as it is on mainnet. index.html shows it until Twin starts. */
let start = null;
/** The state that the words are about. It follows the handle. */
let now = null;
/** Where the handle is, in percent. */
let wanted = 0;
/** Settles when the handle has stopped falling. */
let landed = Promise.resolve();
let busy = false;

// ---- What the page does ----

/** Moves the handle, and has Twin work out what that does to the loan. */
function fallTo(percent, { jump = false } = {}) {
  wanted = Math.min(Math.max(Math.round(percent), 0), MOST);
  $("drop").classList.toggle("jump", jump);
  landed = jump ? Promise.resolve() : new Promise((done) => setTimeout(done, FALL_MS));
  showHandle();
  return work(async () => {
    do {
      const percent = wanted;
      const next = await answer(twin.fallTo(percent), "Working it out…");
      await landed;
      now = next;
      show();
    } while (now.fall !== wanted);
  });
}

async function liquidate() {
  await work(async () => {
    now = await answer(twin.liquidate(), "Liquidating…");
  });
  if (now.fall !== wanted) fallTo(wanted, { jump: true });
}

/**
 * Does one thing at a time. If the engine stops, the saved run takes over, at
 * the fall where the handle is.
 */
async function work(task) {
  if (busy || !twin) return;
  busy = true;
  try {
    await task();
  } catch (error) {
    if (recorded) throw error;
    await useRecording(error);
    now = await twin.fallTo(wanted);
  } finally {
    busy = false;
    show();
  }
}

/** Waits for Twin's answer. The main button says so if that takes long. */
async function answer(coming, label) {
  const slow = setTimeout(() => {
    main.firstElementChild.textContent = label;
  }, SLOW_MS);
  try {
    return await coming;
  } finally {
    clearTimeout(slow);
  }
}

async function useRecording({ reason = "start" }) {
  const why = {
    start: "Twin’s engine could not start in this browser.",
    slow: "Twin’s engine took too long to load.",
    stop: "Twin’s engine stopped in this browser.",
  };
  twin = await openRecording();
  recorded = true;
  $("notice-text").textContent = `${why[reason]} This is a saved run from 28 December 2026.`;
  $("notice").hidden = false;
}

// ---- What the page shows ----

function show() {
  const { title, lead, button, copyPrice, facts } = story(now, start);
  setText($("title"), title);
  setText($("lead"), lead);
  $("copy-price").textContent = copyPrice;
  handle.setAttribute("aria-valuetext", describe(copyPrice));

  main.setAttribute("aria-disabled", String(busy));
  if (!busy) {
    main.classList.remove("loading");
    main.dataset.does = button.does;
    main.firstElementChild.textContent =
      recorded && button.does === "liquidate" ? "Show the liquidation" : button.label;
    const alone = button.does === "undo" || now.fall === 0;
    if (alone && document.activeElement === undo) main.focus();
    undo.hidden = alone;
  }

  for (const [id, { value, note, changed }] of Object.entries(facts)) {
    const fact = $(id);
    fact.classList.toggle("changed", changed);
    fact.querySelector(".value").textContent = value;
    fact.querySelector(".note").textContent = note;
  }

  $("calls").hidden = !now.calls;
  now.calls?.forEach((lines, i) => $(`calls-${i + 1}`).replaceChildren(...lines.map(callLine)));
}

function showHandle() {
  const drop = $("drop");
  drop.style.setProperty("--fall", wanted);
  drop.classList.toggle("fallen", wanted > 0);
  $("fall").textContent = `−${wanted}%`;
  handle.setAttribute("aria-valuenow", String(-wanted));
  if (now?.fall !== wanted) handle.setAttribute("aria-valuetext", describe(""));
  for (const stop of stops) stop.setAttribute("aria-pressed", String(Number(stop.value) === wanted));
}

function describe(copyPrice) {
  if (wanted === 0) return "XLM at mainnet’s price";
  return `XLM down ${wanted}%${copyPrice ? `, ${copyPrice} your copy` : ""}`;
}

/** Leaves unchanged text alone, so that screen readers do not repeat it. */
function setText(element, text) {
  if (element.textContent !== text) element.textContent = text;
}

function callLine({ depth, who, call, result }) {
  const line = document.createElement("li");
  line.style.setProperty("--depth", depth);
  const parts = { who, call, result: result && `→ ${result}` };
  for (const [part, text] of Object.entries(parts)) {
    if (!text) continue;
    const span = document.createElement("span");
    span.className = part;
    span.textContent = text;
    line.append(span, " ");
  }
  return line;
}

// ---- What the visitor does ----

main.addEventListener("click", () => {
  if (busy || !twin) return;
  const actions = { drop: () => fallTo(60), liquidate, undo: () => fallTo(0) };
  actions[main.dataset.does]();
});
undo.addEventListener("click", () => fallTo(0));
for (const stop of stops) stop.addEventListener("click", () => fallTo(Number(stop.value)));

/** The fall at a height on the screen, for the middle of the handle. */
function fallAt(y) {
  const { top, height } = track.getBoundingClientRect();
  const half = handle.offsetHeight / 2;
  return ((y - top - half) / (height - 2 * half)) * MOST;
}

track.addEventListener("click", ({ target, clientY }) => {
  if (target !== handle) fallTo(fallAt(clientY));
});

handle.addEventListener("pointerdown", (down) => {
  if (down.button !== 0) return;
  handle.setPointerCapture(down.pointerId);
  const { top, height } = handle.getBoundingClientRect();
  const from = fallAt(top + height / 2);
  const step = (track.offsetHeight - height) / MOST;
  // Measured from where the drag began: on a phone, the track moves when the
  // text above it gets longer or shorter.
  handle.onpointermove = ({ pageY }) => {
    const fall = Math.max(0, Math.min(MOST, Math.round(from + (pageY - down.pageY) / step)));
    if (fall !== wanted) fallTo(fall, { jump: true });
  };
});
for (const end of ["pointerup", "pointercancel"]) {
  handle.addEventListener(end, () => {
    handle.onpointermove = null;
  });
}
// Safari on iPhone ignores the first tap after a drag, unless the page listens
// for touches.
addEventListener("touchstart", () => {}, { passive: true });

handle.addEventListener("keydown", (event) => {
  const steps = { ArrowDown: 1, ArrowLeft: 1, ArrowUp: -1, ArrowRight: -1, PageDown: 10, PageUp: -10 };
  const ends = { Home: 0, End: MOST };
  if (event.key in steps) fallTo(wanted + steps[event.key], { jump: true });
  else if (event.key in ends) fallTo(ends[event.key]);
  else return;
  event.preventDefault();
});

$("copy").addEventListener("click", async () => {
  const button = $("copy");
  try {
    await navigator.clipboard.writeText($("command").textContent);
    button.textContent = "Copied";
  } catch {
    getSelection().selectAllChildren($("command"));
    button.textContent = "Selected";
  }
  setTimeout(() => {
    button.textContent = "Copy";
  }, 2000);
});

// ---- Start ----

try {
  twin = await startTwin((progress) => main.style.setProperty("--loaded", progress));
} catch (error) {
  console.warn("Twin could not start:", error);
  try {
    await useRecording(error);
  } catch {
    $("notice-name").textContent = "Not loaded";
    $("notice-text").textContent = "Twin could not be downloaded. Check your connection, then reload.";
    $("notice").hidden = false;
    main.firstElementChild.textContent = "Could not load";
  }
}
if (twin) {
  now = start = twin.start;
  show();
  // Someone may have moved the handle while Twin was loading.
  if (wanted > 0) fallTo(wanted, { jump: true });
}
