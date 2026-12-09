/** Sub-path the web build is served under ("" at the root, "/api/hassio_ingress/…" in Home Assistant), set by mail-web in the page. */
export const webBase = (): string =>
  (typeof window === 'undefined' ? undefined : (window as { __OMW_BASE__?: string }).__OMW_BASE__) ?? '';
