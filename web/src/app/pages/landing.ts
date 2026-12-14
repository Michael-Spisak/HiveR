import { ChangeDetectionStrategy, Component, inject } from '@angular/core';
import { I18n } from '../core/i18n';
import { Icon } from '../ui/icon';

@Component({
  selector: 'app-landing',
  imports: [Icon],
  changeDetection: ChangeDetectionStrategy.OnPush,
  template: `
    <main class="page">
      <div class="head">
        <h1 class="display">{{ i18n.t('landing.title') }}</h1>
        <p class="muted">{{ i18n.t('landing.lead') }}</p>
        <p class="row">
          <a class="btn primary hero" href="/auth/login"
            ><app-icon name="log-in" /> {{ i18n.t('landing.signIn') }}</a
          >
        </p>
      </div>
      <div class="cards">
        <article class="card stack">
          <h2>{{ i18n.t('landing.ownTitle') }}</h2>
          <p class="muted">{{ i18n.t('landing.ownBody') }}</p>
        </article>
        <article class="card stack">
          <h2>{{ i18n.t('landing.safeTitle') }}</h2>
          <p class="muted">{{ i18n.t('landing.safeBody') }}</p>
        </article>
        <article class="card stack">
          <h2>{{ i18n.t('landing.lostTitle') }}</h2>
          <p class="muted">{{ i18n.t('landing.lostBody') }}</p>
        </article>
      </div>
      <p class="small muted">© {{ year }} HiveR</p>
    </main>
  `,
})
export class Landing {
  protected i18n = inject(I18n);
  protected year = new Date().getFullYear();
}
