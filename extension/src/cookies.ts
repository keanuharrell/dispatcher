// chrome.cookies → the bridge's cookie shape.

import type { Cookie } from "./protocol.ts";

/** The subset of chrome.cookies.Cookie this module reads. */
export interface ChromeCookie {
  name: string;
  value: string;
  domain: string;
  path: string;
  secure: boolean;
  httpOnly: boolean;
  sameSite?: string;
  session?: boolean;
  expirationDate?: number;
}

export function toWireCookie(c: ChromeCookie): Cookie {
  const cookie: Cookie = {
    name: c.name,
    value: c.value,
    domain: c.domain,
    path: c.path,
    secure: c.secure,
    http_only: c.httpOnly,
  };
  if (c.sameSite && c.sameSite !== "unspecified") cookie.same_site = c.sameSite;
  if (!c.session && c.expirationDate !== undefined) cookie.expires = c.expirationDate;
  return cookie;
}
