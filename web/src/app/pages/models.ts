import { ChangeDetectionStrategy, Component, inject, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { Actions } from '../core/action';
import { Api } from '../core/api';
import type { Key } from '../core/en';
import { I18n } from '../core/i18n';
import { Fit, Model, Node, Placement } from '../core/models';
import { poll } from '../core/poll';
import { Icon } from '../ui/icon';
import { State } from '../ui/state';

interface Input {
  key: string;
  label: Key;
  type: 'text' | 'number' | 'url';
  required: boolean;
}

@Component({
  selector: 'app-models',
  imports: [FormsModule, Icon, State],
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `
    <main class="page">
      <h1>{{ i18n.t('nav.models') }}</h1>

      <section class="card stack">
        <h2>{{ i18n.t('models.placeTitle') }}</h2>
        <form class="stack" (ngSubmit)="place()">
          <div class="form-grid">
            <div class="field static">
              <label for="p-model">{{ i18n.t('col.model') }}</label>
              <select
                id="p-model"
                class="input"
                name="model"
                [(ngModel)]="model"
                (ngModelChange)="fit.set(null)"
                required
              >
                @for (m of models(); track m.id) {
                  @if (m.enabled) {
                    <option [value]="m.id">{{ m.name }}</option>
                  }
                }
              </select>
            </div>
            <div class="field static">
              <label for="p-node">{{ i18n.t('col.node') }}</label>
              <select
                id="p-node"
                class="input"
                name="node"
                [(ngModel)]="node"
                (ngModelChange)="fit.set(null)"
                required
              >
                @for (n of nodes(); track n.id) {
                  <option [value]="n.id">{{ n.name }}</option>
                }
              </select>
            </div>
            <div class="field static">
              <label for="p-ctx">{{ i18n.t('models.ctx') }}</label>
              <input
                id="p-ctx"
                class="input"
                type="number"
                name="ctx"
                min="256"
                [(ngModel)]="ctx"
                (ngModelChange)="fit.set(null)"
              />
            </div>
          </div>
          @if (fit(); as f) {
            <p role="status">
              {{ i18n.t('fit.' + f.verdict) }}
              {{ i18n.t('fit.ram', { need: f.ram_needed_mb, free: f.ram_available_mb }) }}
            </p>
          }
          <div class="row">
            <button class="btn" type="button" (click)="check()" [disabled]="!model || !node">
              {{ i18n.t('models.check') }}
            </button>
            <button class="btn primary" type="submit" [disabled]="!model || !node">
              {{ i18n.t('models.place') }}
            </button>
          </div>
        </form>
        <div class="scroll-x" tabindex="0">
          <table class="table">
            <thead>
              <tr>
                <th>{{ i18n.t('col.model') }}</th>
                <th>{{ i18n.t('col.node') }}</th>
                <th>{{ i18n.t('col.state') }}</th>
                <th>
                  <span class="sr-only">{{ i18n.t('col.actions') }}</span>
                </th>
              </tr>
            </thead>
            <tbody>
              @for (p of placements(); track p.id) {
                <tr>
                  <td>{{ p.model }}</td>
                  <td>{{ p.node }}</td>
                  <td>
                    <app-state [value]="p.state" />
                    @if (p.error) {
                      <span class="break muted"> {{ p.error }}</span>
                    }
                  </td>
                  <td>
                    <button class="btn compact danger" type="button" (click)="unplace(p)">
                      <app-icon name="trash-2" /> {{ i18n.t('action.remove') }}
                    </button>
                  </td>
                </tr>
              } @empty {
                <tr>
                  <td colspan="4" class="muted">{{ i18n.t('models.noPlacements') }}</td>
                </tr>
              }
            </tbody>
          </table>
        </div>
      </section>

      <section class="card stack">
        <h2>{{ i18n.t('models.catalog') }}</h2>
        <div class="scroll-x" tabindex="0">
          <table class="table">
            <tbody>
              @for (m of models(); track m.id) {
                <tr>
                  <td class="break">
                    {{ m.name }}
                    <span class="muted"
                      >{{ m.kind }} · {{ gb(m.size_bytes) }} · {{ m.license }}</span
                    >
                  </td>
                  <td><app-state [value]="m.enabled ? 'online' : 'disabled'" /></td>
                  <td>
                    <button class="btn compact" type="button" (click)="toggle(m)">
                      {{ i18n.t(m.enabled ? 'action.disable' : 'action.enable') }}
                    </button>
                  </td>
                </tr>
              } @empty {
                <tr>
                  <td class="muted">{{ i18n.t('models.none') }}</td>
                </tr>
              }
            </tbody>
          </table>
        </div>
        <details>
          <summary>{{ i18n.t('models.add') }}</summary>
          <form class="stack" (ngSubmit)="add()" #form="ngForm">
            <div class="form-grid">
              <div class="field static">
                <label for="m-kind">{{ i18n.t('models.kind') }}</label>
                <select id="m-kind" class="input" name="kind" [(ngModel)]="draft['kind']">
                  <option value="chat">chat</option>
                  <option value="embed">embed</option>
                </select>
              </div>
              @for (f of inputs; track f.key) {
                <div class="field static">
                  <label [for]="'m-' + f.key">{{ i18n.t(f.label) }}</label>
                  <input
                    class="input"
                    [id]="'m-' + f.key"
                    [type]="f.type"
                    [name]="f.key"
                    [(ngModel)]="draft[f.key]"
                    [required]="f.required"
                    autocomplete="off"
                  />
                </div>
              }
            </div>
            <p>
              <button class="btn primary" type="submit" [disabled]="form.invalid">
                <app-icon name="plus" /> {{ i18n.t('models.add') }}
              </button>
            </p>
          </form>
        </details>
      </section>
    </main>
  `,
})
export class ModelsPage {
  protected i18n = inject(I18n) as I18n & { t(key: string, p?: Record<string, number>): string };
  private api = inject(Api);
  private actions = inject(Actions);

  protected readonly inputs: Input[] = [
    { key: 'name', label: 'col.name', type: 'text', required: true },
    { key: 'file_url', label: 'models.url', type: 'url', required: true },
    { key: 'sha256', label: 'models.sha', type: 'text', required: true },
    { key: 'size_bytes', label: 'models.size', type: 'number', required: true },
    { key: 'n_layers', label: 'models.layers', type: 'number', required: true },
    { key: 'kv_bytes_per_token', label: 'models.kv', type: 'number', required: true },
    { key: 'default_ctx', label: 'models.ctx', type: 'number', required: false },
    { key: 'compute_buffer_mb', label: 'models.buffer', type: 'number', required: false },
    { key: 'license', label: 'models.license', type: 'text', required: true },
  ];
  protected draft: Record<string, string | number> = { kind: 'chat' };
  protected models = signal<Model[]>([]);
  protected nodes = signal<Node[]>([]);
  protected placements = signal<Placement[]>([]);
  protected fit = signal<Fit | null>(null);
  protected model = '';
  protected node = '';
  protected ctx: number | null = null;

  constructor() {
    poll(() => this.load());
  }

  private async load(): Promise<void> {
    const [models, nodes, placements] = await Promise.all([
      this.api.get<Model[]>('/v1/admin/models'),
      this.api.get<Node[]>('/v1/admin/node-status'),
      this.api.get<Placement[]>('/v1/admin/placements'),
    ]);
    this.models.set(models);
    this.nodes.set(nodes);
    this.placements.set(placements);
  }

  protected gb(bytes: number): string {
    return `${(bytes / 1024 ** 3).toFixed(1)} GB`;
  }

  protected async check(): Promise<void> {
    const ctx = this.ctx ? `&ctx=${this.ctx}` : '';
    await this.actions.run(async () => {
      const r = await this.api.get<{ fit: Fit }>(
        `/v1/admin/models/${this.model}/fit?node_id=${this.node}${ctx}`,
      );
      this.fit.set(r.fit);
    }, null);
  }

  protected async place(): Promise<void> {
    await this.actions.run(() =>
      this.api.post('/v1/admin/placements', {
        model_id: this.model,
        node_id: this.node,
        ctx_size: this.ctx,
      }),
    );
    await this.load();
  }

  protected async unplace(p: Placement): Promise<void> {
    const body = this.i18n
      .t('models.removeBody')
      .replace('{model}', p.model)
      .replace('{node}', p.node);
    await this.actions.confirmed('action.remove', body, () =>
      this.api.delete(`/v1/admin/placements/${p.id}`),
    );
    await this.load();
  }

  protected async toggle(m: Model): Promise<void> {
    await this.actions.run(() =>
      this.api.patch(`/v1/admin/models/${m.id}`, { enabled: !m.enabled }),
    );
    await this.load();
  }

  protected async add(): Promise<void> {
    // Empty optional fields are left out, so the server uses its default.
    // The inputs hand over text; the server wants numbers.
    const numbers = new Set(this.inputs.filter((f) => f.type === 'number').map((f) => f.key));
    const body = Object.fromEntries(
      Object.entries(this.draft)
        .filter(([, v]) => v !== '' && v !== null)
        .map(([k, v]) => [k, numbers.has(k) ? Number(v) : v]),
    );
    if (await this.actions.run(() => this.api.post('/v1/admin/models', body))) {
      this.draft = { kind: 'chat' };
      await this.load();
    }
  }
}
