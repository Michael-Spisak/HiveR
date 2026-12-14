import { ChangeDetectionStrategy, Component, computed, inject, signal } from '@angular/core';
import { Api } from '../core/api';
import type { Key } from '../core/en';
import { I18n } from '../core/i18n';
import { Overview } from '../core/models';
import { poll } from '../core/poll';

@Component({
  selector: 'app-overview',
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `
    <main class="page">
      <h1>{{ i18n.t('nav.overview') }}</h1>
      @if (data(); as d) {
        <section class="tiles" [attr.aria-label]="i18n.t('overview.numbers')">
          @for (t of tiles(); track t.label) {
            <div class="card tile">
              <span class="display">{{ t.value }}</span>
              <span class="muted">{{ i18n.t(t.label) }}</span>
            </div>
          }
        </section>
        <section class="card">
          <h2 class="card-title">{{ i18n.t('overview.health') }}</h2>
          <dl class="facts">
            <dt>{{ i18n.t('overview.oldest') }}</dt>
            <dd>{{ d.health.oldest_pending }} s</dd>
            <dt>{{ i18n.t('overview.reaper') }}</dt>
            <dd>{{ d.health.reaper_lag }} s</dd>
            <dt>{{ i18n.t('overview.webhooks') }}</dt>
            <dd>{{ d.health.webhook_pending }} / {{ d.health.webhook_failed }}</dd>
          </dl>
        </section>
        <section class="card flush scroll-x" tabindex="0">
          <table class="table">
            <caption class="sr-only">
              {{
                i18n.t('overview.running')
              }}
            </caption>
            <thead>
              <tr>
                <th>{{ i18n.t('overview.running') }}</th>
                <th>{{ i18n.t('col.node') }}</th>
                <th>{{ i18n.t('col.attempt') }}</th>
                <th>{{ i18n.t('col.since') }}</th>
              </tr>
            </thead>
            <tbody>
              @for (r of d.running; track r.id) {
                <tr>
                  <td>
                    {{ r.job_type }} <span class="mono muted">{{ r.id.slice(0, 8) }}</span>
                  </td>
                  <td>{{ r.node ?? '–' }}</td>
                  <td>{{ r.attempt }}/{{ r.max_attempts }}</td>
                  <td>{{ i18n.ago(r.running_secs) }}</td>
                </tr>
              } @empty {
                <tr>
                  <td colspan="4" class="muted">{{ i18n.t('overview.idle') }}</td>
                </tr>
              }
            </tbody>
          </table>
        </section>
        @if (d.queues.length) {
          <section class="card flush scroll-x" tabindex="0">
            <table class="table">
              <thead>
                <tr>
                  <th>{{ i18n.t('col.type') }}</th>
                  <th>{{ i18n.t('state.PENDING') }}</th>
                  <th>{{ i18n.t('state.RUNNING') }}</th>
                  <th>{{ i18n.t('state.RETRYING') }}</th>
                </tr>
              </thead>
              <tbody>
                @for (q of d.queues; track q.job_type) {
                  <tr>
                    <td>{{ q.job_type }}</td>
                    <td>{{ q.pending }}</td>
                    <td>{{ q.running }}</td>
                    <td>{{ q.retrying }}</td>
                  </tr>
                }
              </tbody>
            </table>
          </section>
        }
      } @else {
        <div class="skeleton tall"></div>
      }
    </main>
  `,
})
export class OverviewPage {
  protected i18n = inject(I18n);
  private api = inject(Api);
  protected data = signal<Overview | null>(null);
  protected tiles = computed((): { label: Key; value: number }[] => {
    const t = this.data()?.totals;
    if (!t) return [];
    return [
      { label: 'state.PENDING', value: t.pending },
      { label: 'state.RUNNING', value: t.running },
      { label: 'state.RETRYING', value: t.retrying },
      { label: 'state.DEAD', value: t.dead },
      { label: 'overview.todayNew', value: t.today_created },
      { label: 'overview.todayDone', value: t.today_done },
      { label: 'overview.todayFailed', value: t.today_failed },
    ];
  });

  constructor() {
    poll(async () => this.data.set(await this.api.get<Overview>('/v1/admin/overview')));
  }
}
