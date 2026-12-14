import { ChangeDetectionStrategy, Component, inject } from '@angular/core';
import { RouterLink } from '@angular/router';
import { I18n } from '../core/i18n';

@Component({
  selector: 'app-not-found',
  imports: [RouterLink],
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `
    <main class="narrow stack">
      <h1>{{ i18n.t('notFound.title') }}</h1>
      <p>
        <a class="btn" routerLink="/">{{ i18n.t('action.home') }}</a>
      </p>
    </main>
  `,
})
export class NotFound {
  protected i18n = inject(I18n);
}
