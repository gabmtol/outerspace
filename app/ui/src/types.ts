// Mirrors the serde types in app/src-tauri/src/commands.rs and crates/outerspace-core.

export interface DisplayInfo {
  width: number;
  height: number;
  hz: number;
  x: number;
  y: number;
}

export interface DisplayMode {
  width: number;
  height: number;
  hz: number;
}

export type ErrorCode =
  | "driverMissing"
  | "driverDisabled"
  | "restartRequired"
  | "driverFailed"
  | "connectFailed"
  | "installFailed";

export type PowerState =
  | { kind: "off" }
  | { kind: "starting" }
  | { kind: "stopping" }
  | { kind: "on"; display: DisplayInfo }
  | { kind: "error"; code: ErrorCode; message?: string };

/** A display's scale and the ones Windows allows at its resolution, in percent. */
export interface Scales {
  current: number;
  recommended: number;
  available: number[];
}

/** A window on the virtual display. */
export interface DisplayWindow {
  hwnd: number;
  title: string;
  process: string;
  /** `data:` URL of its icon. */
  icon: string | null;
  /** An agent locked its focus: it is told it is active while you work elsewhere. */
  focusLocked: boolean;
}

export interface Status {
  power: PowerState;
  installing: boolean;
  port: number;
  version: string;
  autostart: boolean;
  transparency: boolean;
  /** Windows on the virtual display, front to back (none while it is off). */
  windows: DisplayWindow[];
  /** The chosen resolution, and the ones to choose from. */
  mode: DisplayMode;
  modes: DisplayMode[];
  /** The virtual display's scale, while it is on. */
  scales: Scales | null;
  /** Turn the virtual display on as soon as OuterSpace starts. */
  turnOnAtStart: boolean;
  /** Keep the user's mouse out of the virtual display. */
  fence: boolean;
}

export interface ClientSnippet {
  id: "claude" | "claude-desktop" | "codex" | "opencode";
  name: string;
  monogram: string;
  /// "outdated": configured, but for another copy of outerspace-mcp.exe.
  state: "notConfigured" | "configured" | "outdated";
  command: string;
  configPath: string;
  config: string;
}
