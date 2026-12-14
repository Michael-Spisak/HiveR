import { ChangeDetectionStrategy, Component, inject, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { Actions } from '../core/action';
import { Api } from '../core/api';
import { I18n } from '../core/i18n';
import { Node, OsRun, Release } from '../core/models';
import { poll } from '../core/poll';
import { Icon } from '../ui/icon';
import { State } from '../ui/state';

const FINAL = ['DONE', 'FAILED'];

@Component({
  selector: 'app-updates',
  imports: [FormsModule, Icon, State],
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `
    <main class="page">
      <h1>{{ i18n.t('nav.updates') }}</h1>

      <section class="card stack">
        <h2>{{ i18n.t('updates.nodes') }}</h2>
        @for (n of nodes(); track n.id) {
          <div class="row-between">
            <span class="break"
              >{{ n.name }} <span class="muted">{{ n.os }} {{ n.agent_version }}</span></span
            >
            <span class="row">
              <button class="btn compact" type="button" (click)="check(n)">
                {{ i18n.t('updates.check') }}
              </button>
              <button class="btn compact" type="button" (click)="agent(n)">
                {{ i18n.t('updates.agent') }}
              </button>
            </span>
          </div>
        } @empty {
          <p class="muted">{{ i18n.t('nodes.none') }}</p>
        }
      </section>

      @for (r of runs(); track r.id) {
        <section class="card stack">
          <div class="row-between">
            <h2 class="break">
              {{ nodeName(r.node_id) }}
              <span class="small muted">{{ i18n.date(r.created_at) }}</span>
            </h2>
            <app-state [value]="r.state" />
          </div>
          @if (r.state === 'AWAITING_APPROVAL') {
            <div class="stack">
              @for (p of r.packages; track p.name) {
                <label class="row check">
                  <input
                    type="checkbox"
                    [checked]="!skipped().has(r.id + p.name)"
                    (change)="skip(r.id + p.name)"
                  />
                  <span class="break"
                    >{{ p.name }} <span class="muted">{{ p.from }} → {{ p.to }}</span></span
                  >
                </label>
              }
              <p>
                <button class="btn primary" type="button" (click)="approve(r)">
                  {{ i18n.t('updates.approve') }}
                </button>
              </p>
            </div>
          }
          @if (r.state === 'REBOOT_REQUIRED') {
            <div class="row">
              <input
                class="input"
                [(ngModel)]="confirmName"
                [placeholder]="nodeName(r.node_id)"
                [attr.aria-label]="i18n.t('updates.rebootHelp')"
                autocomplete="off"
              />
              <button
                class="btn danger"
                type="button"
                (click)="reboot(r)"
                [disabled]="confirmName !== nodeName(r.node_id)"
              >
                <app-icon name="power" /> {{ i18n.t('updates.reboot') }}
              </button>
              <p class="muted">{{ i18n.t('updates.rebootHelp') }}</p>
            </div>
          }
          @if (r.log_tail) {
            <details>
              <summary>{{ i18n.t('updates.log') }}</summary>
              <pre class="copy">{{ r.log_tail }}</pre>
            </details>
          }
          @if (!isFinal(r)) {
            <p>
              <button class="btn compact ghost" type="button" (click)="cancel(r)">
                {{ i18n.t('updates.cancel') }}
              </button>
            </p>
          }
        </section>
      }

      <section class="card stack">
        <h2>{{ i18n.t('releases.title') }}</h2>
        <p class="muted">{{ i18n.t('releases.help') }}</p>
        <div class="scroll-x" tabindex="0">
          <table class="table">
            <tbody>
              @for (r of releases(); track r.version + r.os + r.arch) {
                <tr>
                  <td>
                    {{ r.version }} <span class="muted">{{ r.os }} {{ r.arch }}</span>
                  </td>
                  <td class="mono muted">{{ r.sha256.slice(0, 12) }}</td>
                  <td>
                    <button class="btn compact danger" type="button" (click)="remove(r)">
                      <app-icon name="trash-2" /> {{ i18n.t('action.remove') }}
                    </button>
                  </td>
                </tr>
              } @empty {
                <tr>
                  <td class="muted">{{ i18n.t('releases.none') }}</td>
                </tr>
              }
            </tbody>
          </table>
        </div>
        <details>
          <summary>{{ i18n.t('releases.upload') }}</summary>
          <form class="stack" (ngSubmit)="upload()">
            <div class="form-grid">
              <div class="field static">
                <label for="r-version">{{ i18n.t('releases.version') }}</label>
                <input
                  id="r-version"
                  class="input"
                  name="version"
                  [(ngModel)]="version"
                  required
                  autocomplete="off"
                />
              </div>
              <div class="field static">
                <label for="r-os">{{ i18n.t('nodes.system') }}</label>
                <select id="r-os" class="input" name="os" [(ngModel)]="os">
                  <option>linux</option>
                  <option>windows</option>
                  <option>macos</option>
                </select>
              </div>
              <div class="field static">
                <label for="r-arch">{{ i18n.t('releases.arch') }}</label>
                <input id="r-arch" class="input" name="arch" [(ngModel)]="arch" required />
              </div>
              <div class="field static">
                <label for="r-sig">{{ i18n.t('releases.signature') }}</label>
                <input
                  id="r-sig"
                  class="input"
                  name="signature"
                  [(ngModel)]="signature"
                  required
                  autocomplete="off"
                />
              </div>
              <div class="field static">
                <label for="r-file">{{ i18n.t('releases.file') }}</label>
                <input id="r-file" class="input" type="file" (change)="pick($event)" required />
              </div>
            </div>
            <p>
              <button
                class="btn primary"
                type="submit"
                [disabled]="!file() || !version || !signature"
              >
                {{ i18n.t('releases.upload') }}
              </button>
            </p>
          </form>
        </details>
      </section>
    </main>
  `,
})
export class UpdatesPage {
  protected i18n = inject(I18n);
  private api = inject(Api);
  private actions = inject(Actions);

  protected nodes = signal<Node[]>([]);
  protected runs = signal<OsRun[]>([]);
  protected releases = signal<Release[]>([]);
  /** Packages the admin unticked, keyed by run and name. All others are approved. */
  protected skipped = signal(new Set<string>());
  protected file = signal<File | null>(null);
  protected confirmName = '';
  protected version = '';
  protected os = 'linux';
  protected arch = 'x86_64';
  protected signature = '';

  constructor() {
    poll(() => this.load());
  }

  private async load(): Promise<void> {
    const [nodes, runs, releases] = await Promise.all([
      this.api.get<Node[]>('/v1/admin/node-status'),
      this.api.get<OsRun[]>('/v1/admin/os-runs'),
      this.api.get<Release[]>('/v1/admin/releases'),
    ]);
    this.nodes.set(nodes);
    this.runs.set(runs.slice(0, 20));
    this.releases.set(releases);
  }

  private async change(fn: () => Promise<unknown>): Promise<void> {
    await this.actions.run(fn);
    await this.load();
  }

  protected nodeName(id: string): string {
    return this.nodes().find((n) => n.id === id)?.name ?? id.slice(0, 8);
  }

  protected isFinal(r: OsRun): boolean {
    return FINAL.includes(r.state);
  }

  protected skip(key: string): void {
    this.skipped.update((s) => {
      const next = new Set(s);
      if (!next.delete(key)) next.add(key);
      return next;
    });
  }

  protected check(n: Node): Promise<void> {
    return this.change(() => this.api.post(`/v1/admin/nodes/${n.id}/os/check`));
  }

  protected agent(n: Node): Promise<void> {
    return this.change(() => this.api.post(`/v1/admin/nodes/${n.id}/update`));
  }

  protected approve(r: OsRun): Promise<void> {
    const packages = r.packages
      .map((p) => p.name)
      .filter((name) => !this.skipped().has(r.id + name));
    return this.change(() => this.api.post(`/v1/admin/os-runs/${r.id}/approve`, { packages }));
  }

  protected async reboot(r: OsRun): Promise<void> {
    await this.change(() =>
      this.api.post(`/v1/admin/os-runs/${r.id}/reboot`, { confirm: this.confirmName }),
    );
    this.confirmName = '';
  }

  protected async cancel(r: OsRun): Promise<void> {
    const body = this.i18n.t('updates.cancelBody', { name: this.nodeName(r.node_id) });
    await this.actions.confirmed('updates.cancel', body, () =>
      this.api.post(`/v1/admin/os-runs/${r.id}/cancel`),
    );
    await this.load();
  }

  protected pick(e: Event): void {
    this.file.set((e.target as HTMLInputElement).files?.[0] ?? null);
  }

  protected upload(): Promise<void> {
    const q = new URLSearchParams({
      version: this.version,
      os: this.os,
      arch: this.arch,
      signature: this.signature.trim(),
    });
    return this.change(() => this.api.post(`/v1/admin/releases?${q}`, this.file()));
  }

  protected async remove(r: Release): Promise<void> {
    const body = this.i18n.t('releases.removeBody', { version: `${r.version} ${r.os} ${r.arch}` });
    await this.actions.confirmed('action.remove', body, () =>
      this.api.delete(`/v1/admin/releases/${r.version}?os=${r.os}&arch=${r.arch}`),
    );
    await this.load();
  }
}
