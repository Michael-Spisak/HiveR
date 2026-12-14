import { ChangeDetectionStrategy, Component, inject, input, output, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { Actions } from '../core/action';
import { Api } from '../core/api';
import type { Key } from '../core/en';
import { I18n } from '../core/i18n';
import { Node, Window } from '../core/models';
import { clock, toWindows } from '../core/windows';
import { Icon } from '../ui/icon';
import { State } from '../ui/state';

export const DAYS: Key[] = ['day.0', 'day.1', 'day.2', 'day.3', 'day.4', 'day.5', 'day.6'];

/** One node: load, what its schedule says now, and everything an admin can do with it. */
@Component({
  selector: 'app-node-schedule',
  imports: [FormsModule, Icon, State],
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `
    @let n = node();
    <article class="card stack">
      <div class="row-between">
        <h2 class="break">{{ n.name }}</h2>
        <app-state [value]="status()" />
      </div>
      <dl class="facts">
        <dt>{{ i18n.t('nodes.seen') }}</dt>
        <dd>{{ i18n.ago(n.seen_secs_ago) }}</dd>
        <dt>{{ i18n.t('nodes.system') }}</dt>
        <dd>{{ n.os ?? '–' }} {{ n.arch }} {{ n.agent_version }}</dd>
        <dt>{{ i18n.t('nodes.jobs') }}</dt>
        <dd>{{ n.active_jobs }}</dd>
        <dt>CPU</dt>
        <dd>{{ n.cpu_pct === null ? '–' : n.cpu_pct.toFixed(0) + ' %' }}</dd>
        <dt>RAM</dt>
        <dd>{{ gb(n.ram_free_mb) }} / {{ gb(n.ram_total_mb) }}</dd>
        <dt>{{ i18n.t('nodes.disk') }}</dt>
        <dd>{{ gb(n.disk_free_mb) }}</dd>
        @if (n.vram_total_mb) {
          <dt>VRAM</dt>
          <dd>{{ gb(n.vram_total_mb) }}</dd>
        }
        <dt>{{ i18n.t('nodes.schedule') }}</dt>
        <dd>{{ note() }}</dd>
      </dl>

      <div class="row">
        <button
          class="btn compact"
          type="button"
          (click)="mode('auto')"
          [attr.aria-pressed]="n.schedule?.mode === 'auto'"
        >
          {{ i18n.t('mode.auto') }}
        </button>
        <button
          class="btn compact"
          type="button"
          (click)="mode('paused')"
          [attr.aria-pressed]="n.schedule?.mode === 'paused'"
        >
          {{ i18n.t('mode.paused') }}
        </button>
        <button
          class="btn compact"
          type="button"
          (click)="mode('forced')"
          [attr.aria-pressed]="n.schedule?.mode === 'forced'"
        >
          {{ i18n.t('mode.forced') }}
        </button>
        <button class="btn compact" type="button" (click)="drain()">
          {{ i18n.t(n.draining ? 'nodes.undrain' : 'nodes.drain') }}
        </button>
      </div>

      <details (toggle)="edit()">
        <summary>{{ i18n.t('nodes.editSchedule') }}</summary>
        <div class="stack">
          <p class="muted">{{ i18n.t('nodes.scheduleHelp') }}</p>
          <div class="field static">
            <label [for]="'tz-' + n.id">{{ i18n.t('nodes.zone') }}</label>
            <input class="input" [id]="'tz-' + n.id" [(ngModel)]="tz" autocomplete="off" />
          </div>
          @for (w of windows(); track $index) {
            <div class="row-between">
              <span
                >{{ i18n.t(days[w.weekday]) }} {{ clock(w.start_min) }}–{{
                  w.end_min === 1440 ? '24:00' : clock(w.end_min)
                }}</span
              >
              <button
                class="btn icon ghost"
                type="button"
                (click)="remove($index)"
                [attr.aria-label]="i18n.t('action.remove')"
              >
                <app-icon name="x" />
              </button>
            </div>
          }
          <div class="form-grid">
            <div class="field static">
              <label [for]="'day-' + n.id">{{ i18n.t('nodes.day') }}</label>
              <select class="input" [id]="'day-' + n.id" [(ngModel)]="day">
                @for (d of days; track d; let i = $index) {
                  <option [ngValue]="i">{{ i18n.t(d) }}</option>
                }
              </select>
            </div>
            <div class="field static">
              <label [for]="'from-' + n.id">{{ i18n.t('nodes.from') }}</label>
              <input class="input" type="time" [id]="'from-' + n.id" [(ngModel)]="from" />
            </div>
            <div class="field static">
              <label [for]="'to-' + n.id">{{ i18n.t('nodes.to') }}</label>
              <input class="input" type="time" [id]="'to-' + n.id" [(ngModel)]="to" />
            </div>
          </div>
          <div class="row">
            <button class="btn" type="button" (click)="addWindow()">
              <app-icon name="plus" /> {{ i18n.t('nodes.addWindow') }}
            </button>
            <button class="btn primary" type="button" (click)="save()">
              {{ i18n.t('action.save') }}
            </button>
          </div>
        </div>
      </details>

      <details>
        <summary>{{ i18n.t('nodes.manage') }}</summary>
        <div class="stack">
          <div class="row">
            <input
              class="input"
              type="number"
              min="0"
              [(ngModel)]="vram"
              [attr.aria-label]="i18n.t('nodes.vram')"
              [placeholder]="i18n.t('nodes.vram')"
            />
            <button class="btn" type="button" (click)="saveVram()" [disabled]="vram === null">
              {{ i18n.t('action.save') }}
            </button>
          </div>
          <div class="row">
            <button class="btn compact" type="button" (click)="toggle()">
              {{ i18n.t(n.enabled ? 'action.disable' : 'action.enable') }}
            </button>
            <button class="btn compact" type="button" (click)="rotate()">
              {{ i18n.t('nodes.newToken') }}
            </button>
            <button class="btn compact danger" type="button" (click)="revoke()">
              <app-icon name="trash-2" /> {{ i18n.t('nodes.revoke') }}
            </button>
          </div>
        </div>
      </details>
    </article>
  `,
})
export class NodeSchedule {
  readonly node = input.required<Node>();
  readonly changed = output();
  readonly newToken = output<{ name: string; value: string }>();

  protected i18n = inject(I18n);
  private api = inject(Api);
  private actions = inject(Actions);
  protected readonly days = DAYS;
  protected readonly clock = clock;

  // The schedule editor keeps its own copy: the 5 s refresh must not undo typing.
  protected windows = signal<Window[]>([]);
  protected tz = '';
  private editing = false;
  protected day = 0;
  protected from = '18:00';
  protected to = '08:00';
  protected vram: number | null = null;

  protected status(): string {
    const n = this.node();
    if (!n.enabled) return 'disabled';
    if (!n.online) return 'offline';
    return n.draining ? 'draining' : 'online';
  }

  protected gb(mb: number | null): string {
    return mb === null ? '–' : `${(mb / 1024).toFixed(1)} GB`;
  }

  protected note(): string {
    const s = this.node().state;
    if (!s) return '–';
    // A node without windows is open "until" a number no date can hold.
    const at = (secs?: number | null) =>
      secs && secs < 1e11 ? this.i18n.date(new Date(secs * 1000).toISOString()) : null;
    if (s.state === 'open') {
      const end = at(s.ends_at);
      return end ? this.i18n.t('sched.closes', { at: end }) : this.i18n.t('sched.always');
    }
    if (s.state === 'closed') {
      const next = at(s.next_open);
      return next ? this.i18n.t('sched.opens', { at: next }) : this.i18n.t('sched.always');
    }
    if (s.state === 'paused') return this.i18n.t('mode.paused');
    return this.i18n.t('mode.forced');
  }

  protected edit(): void {
    if (this.editing) return;
    this.editing = true;
    this.tz = this.node().schedule?.tz ?? Intl.DateTimeFormat().resolvedOptions().timeZone;
    this.windows.set(this.node().schedule?.windows ?? []);
  }

  protected addWindow(): void {
    this.windows.update((w) =>
      [...w, ...toWindows(this.day, this.from, this.to)].sort(
        (a, b) => a.weekday - b.weekday || a.start_min - b.start_min,
      ),
    );
  }

  protected remove(i: number): void {
    this.windows.update((w) => w.filter((_, j) => j !== i));
  }

  private path(rest = ''): string {
    return `/v1/admin/nodes/${this.node().id}${rest}`;
  }

  private async change(fn: () => Promise<unknown>): Promise<void> {
    if (await this.actions.run(fn)) this.changed.emit();
  }

  protected async save(): Promise<void> {
    await this.change(() =>
      this.api.put(this.path('/schedule'), { tz: this.tz, windows: this.windows() }),
    );
  }

  protected async mode(mode: 'auto' | 'paused' | 'forced'): Promise<void> {
    await this.change(() => this.api.post(this.path('/mode'), { mode }));
  }

  protected async drain(): Promise<void> {
    await this.change(() =>
      this.api.post(this.path('/drain'), { draining: !this.node().draining }),
    );
  }

  protected async saveVram(): Promise<void> {
    await this.change(() => this.api.patch(this.path(), { vram_mb: this.vram }));
  }

  protected async toggle(): Promise<void> {
    await this.change(() => this.api.patch(this.path(), { enabled: !this.node().enabled }));
  }

  protected async rotate(): Promise<void> {
    const name = this.node().name;
    await this.actions.confirmed(
      'nodes.newToken',
      this.i18n.t('nodes.newTokenBody', { name }),
      async () => {
        const r = await this.api.post<{ token: string }>(this.path('/token'));
        this.newToken.emit({ name, value: r.token });
      },
    );
  }

  protected async revoke(): Promise<void> {
    const body = this.i18n.t('nodes.revokeBody', { name: this.node().name });
    if (await this.actions.confirmed('nodes.revoke', body, () => this.api.delete(this.path())))
      this.changed.emit();
  }
}
