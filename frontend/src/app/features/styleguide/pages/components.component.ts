/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Component, signal, ChangeDetectionStrategy } from '@angular/core';
import { FormsModule } from '@angular/forms';
import {
  BorderedRowListComponent,
  ButtonComponent,
  EntryRowComponent,
  RowListColumnHeadingsComponent,
  CheckboxComponent,
  SelectComponent,
  SelectButtonComponent,
  AutoCompleteComponent,
  MenuComponent,
  MenuButtonComponent,
  MenuItem,
  PopoverComponent,
  TooltipDirective,
  InputDirective,
  FormFieldComponent,
  DialogComponent,
  PasswordInputComponent,
  NameFieldComponent,
  NameCheckState,
  TabSwitchComponent,
  TableComponent,
  SettingsSectionComponent,
  SubmitDirective,
} from '@gradient/ui/ui';
import { LabelHelpComponent, StatusBadgeComponent } from '@shared/ui';
import { TerminalComponent, type TerminalSource } from '@shared/terminal';
import { NEVER, Subject, startWith } from 'rxjs';

function echoSource(): TerminalSource {
  const encoder = new TextEncoder();
  const typed = new Subject<Uint8Array>();
  return {
    output: typed.pipe(startWith(encoder.encode('Everything typed here is echoed back.\r\n'))),
    closed: NEVER,
    write: (data) => typed.next(encoder.encode(data === '\r' ? '\r\n' : data)),
    resize: () => undefined,
    dispose: () => typed.complete(),
  };
}

@Component({
  selector: 'app-sg-components',
  standalone: true,
  imports: [
    FormsModule, ButtonComponent, CheckboxComponent, SelectComponent, SelectButtonComponent,
    AutoCompleteComponent, MenuComponent, MenuButtonComponent, PopoverComponent, TooltipDirective, InputDirective,
    FormFieldComponent, LabelHelpComponent, DialogComponent, PasswordInputComponent, NameFieldComponent,
    TabSwitchComponent, TableComponent, SettingsSectionComponent, SubmitDirective, TerminalComponent,
    BorderedRowListComponent, EntryRowComponent, RowListColumnHeadingsComponent, StatusBadgeComponent,
  ],
  templateUrl: './components.component.html',
  changeDetection: ChangeDetectionStrategy.Eager,
  styleUrl: './demo.scss',
})
export class ComponentsComponent {
  name = signal('');
  slug = signal('gradient');
  nameStates: NameCheckState[] = ['idle', 'checking', 'available', 'taken', 'invalid', 'reserved'];
  password = signal('');
  nameInvalid = signal(false);
  urlInvalid = signal(true);
  submits = signal(0);
  accepted = signal(false);
  region = signal('eu');
  window = signal('hours');
  windows = [
    { label: 'Minutes', value: 'minutes' },
    { label: 'Hours', value: 'hours' },
    { label: 'Days', value: 'days' },
    { label: 'Weeks', value: 'weeks' },
  ];
  license = signal<string | null>(null);
  licenses = [
    { label: 'All 10', value: null },
    { label: 'MIT 7', value: 'MIT', color: 'var(--gr-status-info)' },
    { label: 'No license 3', value: 'No license', color: 'var(--gr-border)' },
  ];
  dialogOpen = signal(false);
  echo = echoSource();
  suggestions = ['europe', 'north-america', 'asia'];
  regions = [
    { label: 'Europe', value: 'eu' },
    { label: 'North America', value: 'na' },
  ];
  workerRows = [
    { worker: 'builder-01', state: 'active', builds: 12 },
    { worker: 'builder-02', state: 'draining', builds: 3 },
    { worker: 'builder-03', state: 'active', builds: 0 },
  ];
  menuItems: MenuItem[] = [
    { label: 'Rebuild', icon: 'refresh' },
    { separator: true },
    { label: 'Delete', icon: 'delete', danger: true },
  ];
}
