// Live view of the virtual display. Frames are pulled one at a time from the app's `peek://`
// protocol: the next request goes out only after the previous frame is on screen, so the rate
// adapts to the machine and nothing is captured while the window is minimized. Each request waits
// on the app's side until the display shows something new (202: nothing yet, ask again).
import { convertFileSrc, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { applyI18n, t } from "./i18n";
import type { Status } from "./types";

// At most ~30 fps: smooth enough to follow an agent, and the CPU knob.
const MIN_FRAME_MS = 33;
// The app's GDI fallback has no frame numbers: one copy this often (~10 fps).
const GDI_INTERVAL_MS = 100;
const OFF_RETRY_MS = 1000;

const frame = document.querySelector<HTMLImageElement>("#frame")!;
const empty = document.querySelector<HTMLElement>("#empty")!;
const title = document.querySelector<HTMLElement>("#title")!;
const appWindow = getCurrentWindow();
let previousUrl: string | undefined;
/** Number of the frame on screen; 0 before the first, and with the GDI fallback. */
let shown = 0;

document.querySelector("#btn-close")!.addEventListener("click", () => appWindow.close());
document.querySelector("#btn-minimize")!.addEventListener("click", () => appWindow.minimize());
document.querySelector("#btn-maximize")!.addEventListener("click", () => appWindow.toggleMaximize());

function showOff(): void {
  frame.hidden = true;
  empty.hidden = false;
}

async function next(): Promise<void> {
  if (document.hidden) {
    window.setTimeout(next, OFF_RETRY_MS);
    return;
  }
  const width = Math.max(320, Math.round(frame.parentElement!.clientWidth * window.devicePixelRatio));
  const started = performance.now();
  try {
    const response = await fetch(`${convertFileSrc("frame", "peek")}?w=${width}&since=${shown}&t=${Date.now()}`);
    if (response.status === 202) {
      next();
      return;
    }
    if (response.status !== 200) {
      showOff();
      window.setTimeout(next, OFF_RETRY_MS);
      return;
    }
    const url = URL.createObjectURL(await response.blob());
    frame.src = url;
    await frame.decode().catch(() => undefined);
    if (previousUrl) URL.revokeObjectURL(previousUrl);
    previousUrl = url;
    frame.hidden = false;
    empty.hidden = true;
    shown = Number(response.headers.get("X-Frame") ?? 0);
    const wait = shown > 0 ? MIN_FRAME_MS - (performance.now() - started) : GDI_INTERVAL_MS;
    window.setTimeout(next, Math.max(0, wait));
  } catch {
    showOff();
    window.setTimeout(next, OFF_RETRY_MS);
  }
}

function renderTitle(status: Status): void {
  const power = status.power;
  title.textContent =
    power.kind === "on" ? t("peek.titleOn", { width: power.display.width, height: power.display.height }) : t("peek.title");
}

applyI18n();
await listen<Status>("status", (event) => renderTitle(event.payload));
renderTitle(await invoke<Status>("status"));
next();
