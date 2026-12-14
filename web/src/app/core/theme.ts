import { Injectable, signal } from '@angular/core';

export type Mode = 'light' | 'dark' | 'auto';

@Injectable({ providedIn: 'root' })
export class ThemeService {
  readonly mode = signal<Mode>((localStorage.getItem('mode') as Mode | null) ?? 'auto');
  private media = matchMedia('(prefers-color-scheme: dark)');

  constructor() {
    this.media.addEventListener('change', () => this.applyMode());
    this.applyMode();
  }

  cycle(): void {
    const order: Mode[] = ['light', 'dark', 'auto'];
    const next = order[(order.indexOf(this.mode()) + 1) % 3];
    this.mode.set(next);
    localStorage.setItem('mode', next);
    this.applyMode();
  }

  private applyMode(): void {
    const root = document.documentElement;
    const m = this.mode();
    const dark = m === 'dark' || (m === 'auto' && this.media.matches);
    root.classList.add('theme-switching');
    root.dataset['theme'] = dark ? 'dark' : 'light';
    requestAnimationFrame(() =>
      requestAnimationFrame(() => root.classList.remove('theme-switching')),
    );
  }
}
