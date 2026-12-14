import { ChangeDetectionStrategy, Component, inject, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { Actions } from '../core/action';
import { Api } from '../core/api';
import type { Key } from '../core/en';
import { I18n } from '../core/i18n';
import { App, JobType } from '../core/models';
import { Icon } from '../ui/icon';
import { State } from '../ui/state';

type Limit = 'max_queued' | 'max_jobs_per_day' | 'max_attempts_cap' | 'rate_per_sec';

@Component({
  selector: 'app-apps',
  imports: [FormsModule, Icon, State],
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `
    <main class="page">
      <h1>{{ i18n.t('nav.apps') }}</h1>

      <section class="card stack">
        <h2>{{ i18n.t('apps.add') }}</h2>
        <form class="stack" (ngSubmit)="add()">
          <div class="form-grid">
            <div class="field static">
              <label for="app-name">{{ i18n.t('col.name') }}</label>
              <input
                id="app-name"
                class="input"
                name="name"
                [(ngModel)]="name"
                required
                autocomplete="off"
              />
            </div>
            <div class="field static">
              <label for="app-client">{{ i18n.t('apps.client') }}</label>
              <input
                id="app-client"
                class="input"
                name="client"
                [(ngModel)]="client"
                required
                autocomplete="off"
              />
            </div>
          </div>
          <p class="small muted">{{ i18n.t('name.rule') }}</p>
          <fieldset class="row">
            <legend>{{ i18n.t('apps.types') }}</legend>
            @for (t of types(); track t.name) {
              <label class="row check"
                ><input
                  type="checkbox"
                  [checked]="chosen().includes(t.name)"
                  (change)="choose(t.name)"
                />
                {{ t.name }}</label
              >
            }
          </fieldset>
          <p>
            <button class="btn primary" type="submit" [disabled]="!valid() || !client.trim()">
              <app-icon name="plus" /> {{ i18n.t('apps.add') }}
            </button>
          </p>
        </form>
      </section>

      @if (secret(); as s) {
        <section class="card stack">
          <p>{{ i18n.t('apps.secretOnce', { name: s.name }) }}</p>
          <pre class="copy">{{ s.value }}</pre>
          <p class="row">
            <button class="btn compact ghost" type="button" (click)="secret.set(null)">
              {{ i18n.t('action.close') }}
            </button>
          </p>
        </section>
      }

      <div class="cards">
        @for (a of apps(); track a.id) {
          <article class="card stack">
            <div class="row-between">
              <h2 class="break">{{ a.name }}</h2>
              <app-state [value]="a.enabled ? 'online' : 'disabled'" />
            </div>
            <dl class="facts">
              <dt>{{ i18n.t('apps.client') }}</dt>
              <dd class="mono">{{ a.sso_client_id }}</dd>
              <dt>{{ i18n.t('apps.types') }}</dt>
              <dd>{{ a.allowed_job_types.join(', ') || '–' }}</dd>
              <dt>AI</dt>
              <dd>{{ i18n.t(a.ai_enabled ? 'yes' : 'no') }}</dd>
            </dl>
            <details>
              <summary>{{ i18n.t('apps.settings') }}</summary>
              <form class="stack" (ngSubmit)="save(a)">
                <fieldset class="row">
                  <legend>{{ i18n.t('apps.types') }}</legend>
                  @for (t of types(); track t.name) {
                    <label class="row check"
                      ><input
                        type="checkbox"
                        [checked]="a.allowed_job_types.includes(t.name)"
                        (change)="allow(a, t.name)"
                      />
                      {{ t.name }}</label
                    >
                  }
                </fieldset>
                <div class="field static">
                  <label [for]="'hook-' + a.id">{{ i18n.t('apps.webhook') }}</label>
                  <input
                    class="input"
                    type="url"
                    [id]="'hook-' + a.id"
                    name="hook"
                    [(ngModel)]="a.webhook_url"
                    placeholder="https://"
                  />
                </div>
                <div class="form-grid">
                  @for (l of limits; track l.field) {
                    <div class="field static">
                      <label [for]="l.field + a.id">{{ i18n.t(l.label) }}</label>
                      <input
                        class="input"
                        type="number"
                        min="1"
                        [id]="l.field + a.id"
                        [name]="l.field"
                        [(ngModel)]="a[l.field]"
                        required
                      />
                    </div>
                  }
                </div>
                <label class="row check"
                  ><input type="checkbox" name="ai" [(ngModel)]="a.ai_enabled" />
                  {{ i18n.t('apps.ai') }}</label
                >
                <div class="row">
                  <button class="btn primary" type="submit">{{ i18n.t('action.save') }}</button>
                  <button class="btn" type="button" (click)="toggle(a)">
                    {{ i18n.t(a.enabled ? 'action.disable' : 'action.enable') }}
                  </button>
                  <button class="btn" type="button" (click)="newSecret(a)">
                    {{ i18n.t('apps.newSecret') }}
                  </button>
                </div>
              </form>
            </details>
          </article>
        }
      </div>
    </main>
  `,
})
export class AppsPage {
  protected i18n = inject(I18n);
  private api = inject(Api);
  private actions = inject(Actions);

  protected readonly limits: { field: Limit; label: Key }[] = [
    { field: 'max_queued', label: 'apps.maxQueued' },
    { field: 'max_jobs_per_day', label: 'apps.maxDay' },
    { field: 'max_attempts_cap', label: 'apps.maxAttempts' },
    { field: 'rate_per_sec', label: 'apps.rate' },
  ];
  protected apps = signal<App[]>([]);
  protected types = signal<JobType[]>([]);
  protected chosen = signal<string[]>([]);
  protected secret = signal<{ name: string; value: string } | null>(null);
  protected name = '';
  protected client = '';

  protected valid(): boolean {
    return /^[a-z0-9-]{2,32}$/.test(this.name);
  }

  constructor() {
    void this.load();
  }

  private async load(): Promise<void> {
    await this.actions.run(async () => {
      const [apps, types] = await Promise.all([
        this.api.get<App[]>('/v1/admin/apps'),
        this.api.get<JobType[]>('/v1/admin/job-types'),
      ]);
      this.apps.set(apps);
      this.types.set(types);
    }, null);
  }

  private flip(list: string[], name: string): string[] {
    return list.includes(name) ? list.filter((x) => x !== name) : [...list, name];
  }

  protected choose(name: string): void {
    this.chosen.update((c) => this.flip(c, name));
  }

  protected allow(a: App, name: string): void {
    a.allowed_job_types = this.flip(a.allowed_job_types, name);
  }

  protected async add(): Promise<void> {
    const ok = await this.actions.run(() =>
      this.api.post('/v1/admin/apps', {
        name: this.name.trim(),
        sso_client_id: this.client.trim(),
        allowed_job_types: this.chosen(),
      }),
    );
    if (!ok) return;
    this.name = this.client = '';
    this.chosen.set([]);
    await this.load();
  }

  private async patch(a: App, body: Partial<App>): Promise<void> {
    await this.actions.run(() => this.api.patch(`/v1/admin/apps/${a.id}`, body));
    await this.load();
  }

  protected save(a: App): Promise<void> {
    return this.patch(a, {
      allowed_job_types: a.allowed_job_types,
      webhook_url: a.webhook_url ?? '',
      max_queued: a.max_queued,
      max_jobs_per_day: a.max_jobs_per_day,
      max_attempts_cap: a.max_attempts_cap,
      rate_per_sec: a.rate_per_sec,
      ai_enabled: a.ai_enabled,
    });
  }

  protected async toggle(a: App): Promise<void> {
    if (a.enabled) {
      const body = this.i18n.t('apps.disableBody', { name: a.name });
      await this.actions.confirmed('action.disable', body, () =>
        this.api.patch(`/v1/admin/apps/${a.id}`, { enabled: false }),
      );
      await this.load();
    } else {
      await this.patch(a, { enabled: true });
    }
  }

  protected async newSecret(a: App): Promise<void> {
    await this.actions.confirmed(
      'apps.newSecret',
      this.i18n.t('apps.newSecretBody', { name: a.name }),
      async () => {
        const r = await this.api.post<{ secret: string }>(`/v1/admin/apps/${a.id}/webhook-secret`);
        this.secret.set({ name: a.name, value: r.secret });
      },
    );
  }
}
