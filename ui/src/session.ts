// Only the login POST carries the file credential. Never follow a redirect
// with it; subsequent requests, including stream reconnects, use the cookie.
function request(path: string, options: RequestInit) {
  return fetch(path, { credentials: 'same-origin', redirect: 'error', cache: 'no-store', ...options });
}
export function login(token: string, signal: AbortSignal) {
  return request('/auth/session', { method: 'POST', headers: { Authorization: `Bearer ${token.trim()}` }, signal });
}
export function logout() {
  return request('/auth/session', { method: 'DELETE' });
}
export function read(path: '/api/snapshot' | '/api/events', signal: AbortSignal) {
  return request(path, { signal });
}
