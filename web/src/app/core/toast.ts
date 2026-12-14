import { Injectable, signal } from '@angular/core';

export interface Toast {
  id: number;
  text: string;
  kind: 'ok' | 'error';
}

const LIFETIME_MS = 5000;

@Injectable({ providedIn: 'root' })
export class ToastService {
  readonly items = signal<Toast[]>([]);
  private n = 0;
  private timers = new Map<number, ReturnType<typeof setTimeout>>();

  show(text: string, kind: Toast['kind'] = 'ok'): void {
    const id = ++this.n;
    this.items.update((l) => [...l, { id, text, kind }]);
    this.resume(id);
  }
  error(text: string): void {
    this.show(text, 'error');
  }
  dismiss(id: number): void {
    this.pause(id);
    this.items.update((l) => l.filter((t) => t.id !== id));
  }
  /** Hovering a toast keeps it on screen. */
  pause(id: number): void {
    clearTimeout(this.timers.get(id));
    this.timers.delete(id);
  }
  resume(id: number): void {
    this.pause(id);
    this.timers.set(
      id,
      setTimeout(() => this.dismiss(id), LIFETIME_MS),
    );
  }
}
