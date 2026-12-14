import { Injectable, signal } from '@angular/core';
import { de } from './de';
import { en, type Key } from './en';

export type Lang = 'en' | 'de';
const dict: Record<Lang, Record<Key, string>> = { en, de };

@Injectable({ providedIn: 'root' })
export class I18n {
  readonly lang = signal<Lang>(this.initial());

  private initial(): Lang {
    const saved = localStorage.getItem('lang');
    if (saved === 'en' || saved === 'de') return saved;
    return navigator.language.toLowerCase().startsWith('de') ? 'de' : 'en';
  }

  set(l: Lang): void {
    this.lang.set(l);
    localStorage.setItem('lang', l);
    document.documentElement.lang = l;
  }

  /** Looks up a text. `{name}` placeholders are replaced from `params`. */
  t(key: Key, params?: Record<string, string | number>): string {
    let s: string | undefined = dict[this.lang()][key] ?? en[key];
    if (s !== undefined && params)
      for (const [k, v] of Object.entries(params)) s = s.replaceAll(`{${k}}`, String(v));
    return s as string;
  }

  /** "5 s ago" style age from a number of seconds. */
  ago(secs: number | null): string {
    if (secs === null) return this.t('time.never');
    const s = Math.max(0, Math.round(secs));
    const [n, unit] =
      s < 60
        ? [s, 's']
        : s < 3600
          ? [s / 60, 'min']
          : s < 86400
            ? [s / 3600, 'h']
            : [s / 86400, 'd'];
    return this.t('time.ago', { n: `${Math.floor(n)} ${unit}` });
  }

  date(iso: string | null): string {
    if (!iso) return '–';
    return new Intl.DateTimeFormat(this.lang(), { dateStyle: 'medium', timeStyle: 'short' }).format(
      new Date(iso),
    );
  }
}
