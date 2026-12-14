import { ChangeDetectionStrategy, Component, inject, signal } from '@angular/core';
import { Api } from '../core/api';
import { I18n } from '../core/i18n';
import { Audit } from '../core/models';
import { poll } from '../core/poll';

@Component({
  selector: 'app-audit',
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `
    <main class="page">
      <h1>{{ i18n.t('nav.audit') }}</h1>
      <div class="card flush scroll-x" tabindex="0">
        <table class="table">
          <thead>
            <tr>
              <th>{{ i18n.t('audit.when') }}</th>
              <th>{{ i18n.t('audit.who') }}</th>
              <th>{{ i18n.t('audit.what') }}</th>
              <th>{{ i18n.t('audit.target') }}</th>
            </tr>
          </thead>
          <tbody>
            @for (a of entries(); track a.id) {
              <tr>
                <td>{{ i18n.date(a.ts) }}</td>
                <td class="break">{{ a.actor_id }}</td>
                <td>{{ a.action }}</td>
                <td class="break mono muted">{{ a.target_type }} {{ a.target_id }}</td>
              </tr>
            } @empty {
              <tr>
                <td colspan="4" class="muted">{{ i18n.t('audit.none') }}</td>
              </tr>
            }
          </tbody>
        </table>
      </div>
    </main>
  `,
})
export class AuditPage {
  protected i18n = inject(I18n);
  private api = inject(Api);
  protected entries = signal<Audit[]>([]);

  constructor() {
    poll(
      async () => this.entries.set(await this.api.get<Audit[]>('/v1/admin/audit?limit=100')),
      15000,
    );
  }
}
