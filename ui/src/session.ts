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
export const csrfSlot = 'tomte.csrf';
export const authMismatch = (status: number) =>
  status === 401 || status === 403;
export const reauthenticate = {
  state: 'reauthenticate',
  message:
    'The browser session changed or expired. Sign in again to use the controls.',
} as const;

export async function lockTab(storage: Storage) {
  const csrf = storage.getItem(csrfSlot) ?? '';
  try {
    const reply = await logout(csrf);
    if (authMismatch(reply.status)) return reauthenticate;
    if (reply.ok) {
      storage.removeItem(csrfSlot);
      return { state: 'locked', message: '' } as const;
    }
  } catch {
    /* No confirmation: keep the token for a retry. */
  }
  return {
    state: 'retry-lock',
    message: 'Revocation was not confirmed. Retry Lock dashboard.',
  } as const;
}
export function read(
  path: '/api/snapshot' | '/api/events',
  signal: AbortSignal,
  watermark?: string,
  csrf?: string,
) {
  return request(path, {
    signal,
    headers: {
      ...(watermark ? { 'Last-Event-ID': watermark } : {}),
      ...(csrf ? { 'X-Tomte-CSRF': csrf } : {}),
    },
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
  onMismatch: () => void,
) {
  const key = crypto.randomUUID();
  const body = JSON.stringify({ ...fields, expected_version });
  return async () => {
    const response = await request(`/api/${action}`, {
      method: 'POST',
      signal,
      headers: {
        'Content-Type': 'application/json',
        'Idempotency-Key': key,
        'X-Tomte-CSRF': csrf,
      },
      body,
    });
    if (!signal.aborted && authMismatch(response.status)) onMismatch();
    return response;
  };
}
