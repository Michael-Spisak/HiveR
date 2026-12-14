import { ChangeDetectionStrategy, Component, inject, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { Actions } from '../core/action';
import { Api } from '../core/api';
import { I18n } from '../core/i18n';
import { Node } from '../core/models';
import { poll } from '../core/poll';
import { Icon } from '../ui/icon';
import { NodeSchedule } from './node-schedule';

@Component({
  selector: 'app-nodes',
  imports: [FormsModule, Icon, NodeSchedule],
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `
    <main class="page">
      <h1>{{ i18n.t('nav.nodes') }}</h1>

      <section class="card stack">
        <h2>{{ i18n.t('nodes.add') }}</h2>
        <form class="row" (ngSubmit)="add()">
          <div class="field static grow">
            <label for="node-name">{{ i18n.t('col.name') }}</label>
            <input
              id="node-name"
              class="input"
              name="name"
              [(ngModel)]="name"
              required
              pattern="[a-z0-9-]{2,32}"
              maxlength="32"
              autocomplete="off"
            />
          </div>
          <button class="btn primary" type="submit" [disabled]="!valid()">
            <app-icon name="plus" /> {{ i18n.t('nodes.add') }}
          </button>
        </form>
        <p class="small muted">{{ i18n.t('name.rule') }}</p>
        @if (token(); as t) {
          <p>{{ i18n.t('nodes.tokenOnce', { name: t.name }) }}</p>
          <pre class="copy">{{ t.value }}</pre>
          <p class="muted">{{ i18n.t('nodes.setup') }}</p>
          <pre class="copy">{{ setup }}</pre>
          <div class="row">
            <button class="btn compact" type="button" (click)="copy(t.value)">
              <app-icon name="copy" /> {{ i18n.t('action.copy') }}
            </button>
            <button class="btn compact ghost" type="button" (click)="token.set(null)">
              {{ i18n.t('action.close') }}
            </button>
          </div>
        }
      </section>

      @if (nodes(); as list) {
        <div class="cards">
          @for (n of list; track n.id) {
            <app-node-schedule [node]="n" (changed)="load()" (newToken)="token.set($event)" />
          } @empty {
            <p class="muted">{{ i18n.t('nodes.none') }}</p>
          }
        </div>
      } @else {
        <div class="skeleton tall"></div>
      }
    </main>
  `,
})
export class NodesPage {
  protected i18n = inject(I18n);
  private api = inject(Api);
  private actions = inject(Actions);
  protected name = '';
  protected nodes = signal<Node[] | null>(null);
  protected token = signal<{ name: string; value: string } | null>(null);
  protected readonly setup = `curl -fsSL ${location.origin}/install.sh -o install.sh && sudo bash install.sh`;

  protected valid(): boolean {
    return /^[a-z0-9-]{2,32}$/.test(this.name);
  }

  constructor() {
    poll(() => this.load());
  }

  protected async load(): Promise<void> {
    this.nodes.set(await this.api.get<Node[]>('/v1/admin/node-status'));
  }

  protected async add(): Promise<void> {
    const name = this.name.trim();
    await this.actions.run(async () => {
      const r = await this.api.post<{ token: string }>('/v1/admin/nodes', { name });
      this.token.set({ name, value: r.token });
      this.name = '';
    });
    await this.load();
  }

  protected copy(text: string): void {
    void this.actions.run(() => navigator.clipboard.writeText(text), 'toast.copied');
  }
}
