import { Injectable, inject, signal } from '@angular/core';
import { Api, csrfToken } from './api';

export interface Me {
  email: string;
  csrf: string;
}

@Injectable({ providedIn: 'root' })
export class Session {
  private api = inject(Api);
  readonly me = signal<Me | null>(null);
  readonly loaded = signal(false);

  /** Asks the server who is signed in. 401 means nobody. */
  async refresh(): Promise<Me | null> {
    try {
      const me = await this.api.get<Me>('/v1/admin/me');
      csrfToken.set(me.csrf);
      this.me.set(me);
    } catch {
      this.me.set(null);
    }
    this.loaded.set(true);
    return this.me();
  }

  async signOut(): Promise<void> {
    try {
      await this.api.post('/auth/logout');
    } finally {
      this.me.set(null);
    }
  }
}
