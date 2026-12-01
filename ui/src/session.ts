// Only the login POST carries the file credential. Never follow a redirect
// with it; subsequent requests, including stream reconnects, use the cookie.
function request(path: string, options: RequestInit) {
  return fetch(path, {
    credentials: 'same-origin',
    redirect: 'error',
    cache: 'no-store',
    ...options,
  });
}
export function login(token: string, signal: AbortSignal) {
  return request('/auth/session', {
    method: 'POST',
    headers: { Authorization: `Bearer ${token.trim()}` },
    signal,
  });
}
export function logout(csrf: string) {
  return request('/auth/logout', {
    method: 'POST',
    headers: { 'X-Tomte-CSRF': csrf },
  });
}
export function read(
  path: '/api/snapshot' | '/api/events',
  signal: AbortSignal,
  watermark?: string,
) {
  return request(path, {
    signal,
    headers: watermark ? { 'Last-Event-ID': watermark } : {},
  });
}
export type Action =
  'acknowledge' | 'resolve' | 'clear-cause' | 'answer-decision' | 'steer';
export function mutation(
  action: Action,
  expected_version: number,
  fields: Record<string, unknown>,
  csrf: string,
  signal: AbortSignal,
) {
  const key = crypto.randomUUID();
  const body = JSON.stringify({ ...fields, expected_version });
  return () =>
    request(`/api/${action}`, {
      method: 'POST',
      signal,
      headers: {
        'Content-Type': 'application/json',
        'Idempotency-Key': key,
        'X-Tomte-CSRF': csrf,
      },
      body,
    });
}
