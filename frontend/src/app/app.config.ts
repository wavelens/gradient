/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ApplicationConfig, APP_INITIALIZER, provideBrowserGlobalErrorListeners, inject } from '@angular/core';
import {
  RouteReuseStrategy,
  provideRouter,
  TitleStrategy,
  withInMemoryScrolling,
  withNavigationErrorHandler,
  withRouterConfig,
} from '@angular/router';
import { provideHttpClient, withInterceptors, withXhr } from '@angular/common/http';

import { routes } from './app.routes';
import { errorInterceptor } from '@core/interceptors/error.interceptor';
import { ConfigService } from '@core/services/config.service';
import { GradientTitleStrategy } from '@core/title/gradient-title-strategy';
import { ParamReuseStrategy } from '@core/routing/param-reuse-strategy';
import { provideScrollToTopOnPageChange } from '@core/routing/scroll-to-top';
import { reloadOnMissingScript } from '@core/routing/reload-on-missing-script';

export const appConfig: ApplicationConfig = {
  providers: [
    provideBrowserGlobalErrorListeners(),
    provideRouter(
      routes,
      withRouterConfig({ paramsInheritanceStrategy: 'always' }),
      withInMemoryScrolling(),
      withNavigationErrorHandler(reloadOnMissingScript),
    ),
    provideScrollToTopOnPageChange(),
    { provide: TitleStrategy, useClass: GradientTitleStrategy },
    { provide: RouteReuseStrategy, useClass: ParamReuseStrategy },
    provideHttpClient(withXhr(), 
      withInterceptors([errorInterceptor])
    ),
    {
      provide: APP_INITIALIZER,
      useFactory: () => {
        const configService = inject(ConfigService);
        return () => configService.load();
      },
      multi: true,
    },
  ]
};
