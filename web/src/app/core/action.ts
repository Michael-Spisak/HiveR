import { Injectable, inject } from '@angular/core';
import { ApiError } from './api';
import { Dialogs } from './dialogs';
import type { Key } from './en';
import { I18n } from './i18n';
import { ToastService } from './toast';

@Injectable({ providedIn: 'root' })
export class Actions {
  private dialogs = inject(Dialogs);
  private toast = inject(ToastService);
  private i18n = inject(I18n);

  /** Runs a change. Shows the outcome as a toast. Resolves true when it worked. */
  async run(fn: () => Promise<unknown>, success: Key | null = 'toast.saved'): Promise<boolean> {
    try {
      await fn();
      if (success) this.toast.show(this.i18n.t(success));
      return true;
    } catch (e) {
      this.toast.error(this.message(e as ApiError));
      return false;
    }
  }

  /** Like `run`, after one confirm step that names the effect. */
  async confirmed(title: Key, body: string, fn: () => Promise<unknown>): Promise<boolean> {
    const t = this.i18n.t(title);
    return (await this.dialogs.confirm(t, body, t)) && this.run(fn, 'toast.done');
  }

  message(e: ApiError): string {
    if (e.status === 0) return this.i18n.t('err.network');
    if (e.status === 401) return this.i18n.t('err.signedOut');
    if (e.status === 429) return this.i18n.t('err.rate');
    return e.message || this.i18n.t('err.generic');
  }
}
