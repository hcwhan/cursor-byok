//! Defines which pages Grok Build can open and strips credentials from what it reads.

/** Where BYOK said it listens; nothing but this computer is ever connected to. */
export function connectionOf({ origin, token }) {
  const url = new URL(origin);
  if (url.protocol !== 'http:' || !['127.0.0.1', '[::1]'].includes(url.hostname)
      || !url.port || url.origin !== origin || !/^[a-f0-9]{32}$/.test(token)) {
    throw new Error('BYOK 给的连接地址不对。');
  }
  return { origin, token };
}

export function isWeb(value) {
  return URL.canParse(value) && ['http:', 'https:'].includes(new URL(value).protocol);
}

/** BYOK's own pages manage the user's API keys; every name this computer gives itself leads to them. */
export function isByok(value, byok) {
  const { hostname, port } = new URL(value);
  return port === new URL(byok).port && /^(127\.0\.0\.1|\[::1\]|(.+\.)?localhost)$/.test(hostname);
}

export function webUrl(value, byok, base) {
  if (!URL.canParse(value, base) || !isWeb(new URL(value, base).href)) throw new Error('Expected an http or https URL.');
  const url = new URL(value, base);
  if (url.username || url.password) throw new Error('Expected an http or https URL without a user name or password.');
  if (isByok(url.href, byok)) throw new Error('BYOK itself cannot be opened by Grok Build.');
  return url.href;
}

export function safeHeaders(headers = {}) {
  return Object.fromEntries(Object.entries(headers).filter(([name]) =>
    /^(accept|content-type|content-length|cache-control|date|server|vary|origin|sec-fetch-mode)$/i.test(name)));
}

export function safeUrl(value) {
  const url = new URL(value);
  for (const key of url.searchParams.keys()) {
    if (/password|token|secret|session|api[-_]?key|signature|^code$/i.test(key)) url.searchParams.set(key, '[redacted]');
  }
  url.username = '';
  url.password = '';
  url.hash = '';
  return url.href;
}
