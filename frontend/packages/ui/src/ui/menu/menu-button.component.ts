/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { ChangeDetectionStrategy, Component, booleanAttribute, input } from '@angular/core';
import { ButtonComponent } from '../button/button.component';
import { MenuItem } from '../types';
import { MenuComponent } from './menu.component';

@Component({
  selector: 'gr-menu-button',
  standalone: true,
  imports: [ButtonComponent, MenuComponent],
  template: `
    @if (items().length) {
      <button grButton icon="more_vert" severity="secondary" [size]="size()" [text]="text()" aria-haspopup="menu"
        [attr.aria-label]="label()" [attr.aria-expanded]="menu.isOpen()" (click)="menu.toggle($event)"></button>
      <gr-menu #menu [model]="items()" />
    }
  `,
  styles: `:host { display: contents; }`,
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class MenuButtonComponent {
  items = input.required<readonly MenuItem[]>();
  label = input.required<string>();
  size = input<'small' | 'normal'>('small');
  text = input(false, { transform: booleanAttribute });
}
