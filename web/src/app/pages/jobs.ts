import { ChangeDetectionStrategy, Component, inject, signal } from '@angular/core';
import { FormsModule } from '@angular/forms';
import { Actions } from '../core/action';
import { Api } from '../core/api';
import { I18n } from '../core/i18n';
import { Dead, Job } from '../core/models';
import { poll } from '../core/poll';
import { Icon } from '../ui/icon';
import { State } from '../ui/state';

export const STATES = ['PENDING', 'RUNNING', 'RETRYING', 'DONE', 'DEAD', 'CANCELED'] as const;

@Component({
  selector: 'app-jobs',
  imports: [FormsModule, Icon, State],
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `
    <main class="page">
      <h1>{{ i18n.t('nav.jobs') }}</h1>

      @if (dead().length) {
        <section class="stack">
          <h2>{{ i18n.t('jobs.dead') }}</h2>
          <div class="card flush scroll-x" tabindex="0">
            <table class="table">
              <thead>
                <tr>
                  <th>{{ i18n.t('col.job') }}</th>
                  <th>{{ i18n.t('col.error') }}</th>
                  <th>{{ i18n.t('col.age') }}</th>
                  <th>
                    <span class="sr-only">{{ i18n.t('col.actions') }}</span>
                  </th>
                </tr>
              </thead>
              <tbody>
                @for (d of dead(); track d.job_id) {
                  <tr>
                    <td>
                      {{ d.app }} · {{ d.job_type }}
                      <span class="mono muted">{{ d.job_id.slice(0, 8) }}</span>
                    </td>
                    <td class="break">{{ d.last_error }}</td>
                    <td>{{ i18n.ago(d.age_secs) }}</td>
                    <td>
                      <div class="row">
                        <button class="btn compact" type="button" (click)="replay(d)">
                          <app-icon name="rotate-ccw" /> {{ i18n.t('jobs.replay') }}
                        </button>
                        <button class="btn compact danger" type="button" (click)="discard(d)">
                          <app-icon name="trash-2" /> {{ i18n.t('jobs.discard') }}
                        </button>
                      </div>
                    </td>
                  </tr>
                }
              </tbody>
            </table>
          </div>
        </section>
      }

      <section class="stack">
        <div class="field static">
          <label for="state">{{ i18n.t('jobs.filter') }}</label>
          <select id="state" class="input" [ngModel]="state()" (ngModelChange)="filter($event)">
            <option value="">{{ i18n.t('jobs.all') }}</option>
            @for (s of states; track s) {
              <option [value]="s">{{ i18n.t('state.' + s) }}</option>
            }
          </select>
        </div>
        <div class="card flush scroll-x" tabindex="0">
          <table class="table">
            <thead>
              <tr>
                <th>{{ i18n.t('col.job') }}</th>
                <th>{{ i18n.t('col.state') }}</th>
                <th>{{ i18n.t('col.attempt') }}</th>
                <th>{{ i18n.t('col.age') }}</th>
                <th>{{ i18n.t('col.error') }}</th>
              </tr>
            </thead>
            <tbody>
              @for (j of jobs(); track j.id) {
                <tr>
                  <td>
                    {{ j.app }} · {{ j.job_type }}
                    <span class="mono muted">{{ j.id.slice(0, 8) }}</span>
                  </td>
                  <td><app-state [value]="j.state" /></td>
                  <td>{{ j.attempt }}/{{ j.max_attempts }}</td>
                  <td>{{ i18n.ago(j.age_secs) }}</td>
                  <td class="break muted">
                    @if (j.error_code) {
                      {{ j.error_code }}: {{ j.error_message }}
                    }
                  </td>
                </tr>
              } @empty {
                <tr>
                  <td colspan="5" class="muted">{{ i18n.t('jobs.none') }}</td>
                </tr>
              }
            </tbody>
          </table>
        </div>
      </section>
    </main>
  `,
})
export class JobsPage {
  // `t` takes a known key; the state names are built here.
  protected i18n = inject(I18n) as I18n & { t(key: string): string };
  private api = inject(Api);
  private actions = inject(Actions);
  protected readonly states = STATES;
  protected state = signal('');
  protected jobs = signal<Job[]>([]);
  protected dead = signal<Dead[]>([]);

  constructor() {
    poll(() => this.load());
  }

  private async load(): Promise<void> {
    const query = this.state() ? `?state=${this.state()}` : '';
    const [jobs, dead] = await Promise.all([
      this.api.get<Job[]>(`/v1/admin/recent-jobs${query}`),
      this.api.get<Dead[]>('/v1/admin/dead'),
    ]);
    this.jobs.set(jobs);
    this.dead.set(dead);
  }

  protected filter(state: string): void {
    this.state.set(state);
    void this.load();
  }

  protected async replay(d: Dead): Promise<void> {
    await this.actions.run(() => this.api.post(`/v1/admin/dlq/${d.job_id}/replay`), 'toast.done');
    await this.load();
  }

  protected async discard(d: Dead): Promise<void> {
    await this.actions.confirmed('jobs.discard', this.i18n.t('jobs.discardBody'), () =>
      this.api.delete(`/v1/admin/dlq/${d.job_id}`),
    );
    await this.load();
  }
}
