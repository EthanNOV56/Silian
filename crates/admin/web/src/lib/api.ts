export class ApiError extends Error {
  status: number;
  payload: Record<string, unknown>;

  constructor(message: string, status: number, payload: Record<string, unknown> = {}) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.payload = payload;
  }
}

let unauthorizedHandler: () => void = () => {};

export function setUnauthorizedHandler(fn: () => void): void {
  unauthorizedHandler = fn;
}

export async function apiFetch<T = Record<string, unknown>>(
  path: string,
  opts: RequestInit = {},
): Promise<T> {
  const headers: Record<string, string> = {
    'Content-Type': 'application/json',
  };
  if (opts.headers && typeof opts.headers === 'object' && !Array.isArray(opts.headers)) {
    const entries =
      opts.headers instanceof Headers
        ? Array.from(opts.headers.entries())
        : Object.entries(opts.headers);
    for (const [k, v] of entries) {
      if (typeof v === 'string') {
        headers[k] = v;
      }
    }
  }
  const res = await fetch(path, {
    credentials: 'same-origin',
    ...opts,
    headers,
  });
  if (res.status === 401) {
    unauthorizedHandler();
    throw new ApiError('unauthorized', 401, { error: 'unauthorized' });
  }
  const text = await res.text();
  let data: Record<string, unknown> = {};
  if (text.trim().length > 0) {
    try {
      const parsed: unknown = JSON.parse(text);
      if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
        data = parsed as Record<string, unknown>;
      }
    } catch {
      data = {};
    }
  }
  if (!res.ok) {
    const errMsg =
      typeof data.error === 'string' && data.error.length > 0
        ? data.error
        : `HTTP ${res.status}`;
    throw new ApiError(errMsg, res.status, data);
  }
  return data as T;
}

export function formatTs(ms: unknown): string {
  if (ms === null || ms === undefined || ms === 0 || ms === '') return '-';
  const num = Number(ms);
  if (!Number.isFinite(num) || num <= 0) return String(ms);
  try {
    return new Date(num).toLocaleString('zh-CN', { hour12: false });
  } catch {
    return String(ms);
  }
}

export function formatBytes(n: unknown): string {
  const num = Number(n);
  if (!Number.isFinite(num) || num <= 0) return '0 B';
  if (num >= 1024 * 1024) return `${(num / (1024 * 1024)).toFixed(2)} MiB`;
  if (num >= 1024) return `${(num / 1024).toFixed(1)} KiB`;
  return `${Math.round(num)} B`;
}

export function errorMessage(err: unknown): string {
  if (err instanceof Error) return err.message;
  return String(err);
}
