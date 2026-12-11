// Messages between the popup and the service worker (chrome.runtime).

import type { ConnectionState } from "./bridge.ts";
import type { PeerConfig, PopupAction } from "./protocol.ts";

export type PopupRequest =
  | { type: "get_state" }
  | { type: "action"; action: PopupAction; input: unknown }
  | { type: "start_daemon" }
  | { type: "reconnect" };

export interface PopupState {
  state: ConnectionState;
  config: PeerConfig;
  /** Captures sent since capture started. */
  captureSent: number;
  extensionId: string;
}

export type PopupResponse =
  | { ok: true; state: PopupState; result?: unknown }
  | { ok: false; state: PopupState; error: string };

/** Pushed to open popups whenever the state changes. */
export interface StateChanged {
  type: "state_changed";
  state: PopupState;
}
