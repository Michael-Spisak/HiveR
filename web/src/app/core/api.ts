import { HttpClient, HttpErrorResponse, HttpInterceptorFn } from '@angular/common/http';
import { Injectable, inject, signal } from '@angular/core';
import { Observable, firstValueFrom } from 'rxjs';

/** Set from `/v1/admin/me`. The server refuses a change from the browser without it. */
export const csrfToken = signal('');

export const csrfInterceptor: HttpInterceptorFn = (req, next) =>
  next(req.method === 'GET' ? req : req.clone({ setHeaders: { 'x-csrf-token': csrfToken() } }));

export interface ApiError {
  status: number;
  code: string;
  message: string;
}

/** The server answers errors as `application/problem+json`. */
export function toApiError(e: unknown): ApiError {
  if (e instanceof HttpErrorResponse) {
    const body = (e.error ?? {}) as { code?: string; detail?: string };
    return { status: e.status, code: body.code ?? 'network', message: body.detail ?? '' };
  }
  return { status: 0, code: 'network', message: '' };
}

@Injectable({ providedIn: 'root' })
export class Api {
  private http = inject(HttpClient);

  get<T>(url: string): Promise<T> {
    return this.run(this.http.get<T>(url));
  }
  post<T>(url: string, body: unknown = {}): Promise<T> {
    return this.run(this.http.post<T>(url, body));
  }
  put<T>(url: string, body: unknown): Promise<T> {
    return this.run(this.http.put<T>(url, body));
  }
  patch<T>(url: string, body: unknown): Promise<T> {
    return this.run(this.http.patch<T>(url, body));
  }
  delete<T>(url: string): Promise<T> {
    return this.run(this.http.delete<T>(url));
  }

  private async run<T>(req: Observable<T>): Promise<T> {
    try {
      return await firstValueFrom(req);
    } catch (e) {
      throw toApiError(e);
    }
  }
}
