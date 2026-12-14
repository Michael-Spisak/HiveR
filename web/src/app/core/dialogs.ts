import { Injectable, signal } from '@angular/core';

export interface ConfirmRequest {
  title: string;
  body: string;
  action: string;
  danger: boolean;
  resolve: (ok: boolean) => void;
}

/** One confirm step that names the effect, as the UI rules require for destructive actions. */
@Injectable({ providedIn: 'root' })
export class Dialogs {
  readonly confirmReq = signal<ConfirmRequest | null>(null);

  confirm(title: string, body: string, action: string, danger = true): Promise<boolean> {
    return new Promise((resolve) =>
      this.confirmReq.set({
        title,
        body,
        action,
        danger,
        resolve: (ok) => {
          this.confirmReq.set(null);
          resolve(ok);
        },
      }),
    );
  }
}
