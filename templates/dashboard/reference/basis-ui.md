# Basis UI 0.1.0: everything a page can use

Read the page of a component in `components/` before you use one that this app does not use yet. It has the
exact props and an example that works. What is not listed here does not exist in this version.

Import from `"@basis/ui"`. Only the chart comes from `"@basis/ui/analytics"`.

| Page | Exports | For |
| --- | --- | --- |
| `components/accordion.md` | Accordion, AccordionContent, AccordionItem, AccordionTrigger | For several sections the user opens one or a few at a time, such as a form's advanced settings. |
| `components/alert.md` | Alert, AlertAction, AlertDescription, AlertTitle | For a message that stays on the page, such as a warning about late data. |
| `components/alert-dialog.md` | AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription, AlertDialogFooter, AlertDialogHeader, AlertDialogMedia, AlertDialogOverlay, AlertDialogPortal, AlertDialogTitle, AlertDialogTrigger | For confirming an action that cannot be undone, such as cancelling an order, which the user must answer before going on. |
| `components/amount-input.md` | AmountInput | For an amount, a par or a rate the user types, such as `1.5MM` or `25bp`: a rate input, such as a yield, a coupon or a spread in percent or basis points, takes `rateSuffixes`. |
| `components/app-shell.md` | AppShell | For the layout of an app's pages: make it the root route's component, and give each page a Page. |
| `components/app-sidebar.md` | AppSidebar | AppShell holds one; use it alone only in a layout of the app's own. |
| `components/avatar.md` | Avatar, AvatarBadge, AvatarFallback, AvatarGroup, AvatarGroupCount, AvatarImage | For a person's picture, or their initials while it loads or when there is none, such as a trade's trader. |
| `components/badge.md` | Badge | For a short status or count beside text, such as a trade's state in a table. |
| `components/breadcrumb.md` | Breadcrumb, BreadcrumbEllipsis, BreadcrumbItem, BreadcrumbLink, BreadcrumbList, BreadcrumbPage, BreadcrumbSeparator | For a trail to the page built by hand. |
| `components/button.md` | Button | For an action on the page, such as submitting a form or opening a dialog. |
| `components/button-group.md` | ButtonGroup, ButtonGroupSeparator, ButtonGroupText | For buttons, inputs or selects that act together and read as one control, such as a split button or a pager. |
| `components/button-link.md` | ButtonLink | For a link that looks like a button, such as "View trades": it stays a link, so it opens in a new tab and reads as one. |
| `components/card.md` | Card, CardAction, CardContent, CardDescription, CardFooter, CardHeader, CardTitle | For a panel that holds one subject on a page, such as a KPI or a form. |
| `components/cell-bar.md` | CellBar | For a value's size against its column's largest, behind its text in a table cell, such as P&L. |
| `components/chart.md` | Chart, ParallaxProvider | For every chart: give it the rows, its `kind`, the `x` column and the `y` column or columns. |
| `components/checkbox.md` | Checkbox | For a choice a form submits, or for choosing items in a list. |
| `components/cn.md` | ClassValue, cn | To choose between whole classes with a condition on an app's own element, such as a loss's colour, so that every class stays written where the lint and Tailwind can read it. |
| `components/collapsible.md` | Collapsible, CollapsibleContent, CollapsibleTrigger | For one section the user shows and hides, such as a filter panel. |
| `components/combobox-root.md` | Combobox | For a list the page holds that is too long to scan. |
| `components/command.md` | Command, CommandEmpty, CommandGroup, CommandInput, CommandList, CommandSeparator | For a searchable list of actions or pages inside a page or a popover. |
| `components/command-palette.md` | CommandPalette | AppShell holds one, and takes its `commands` and `searchEntities`; use it alone only in a layout of the app's own. |
| `components/context-menu.md` | ContextMenu, ContextMenuCheckboxItem, ContextMenuContent, ContextMenuGroup, ContextMenuItem, ContextMenuLabel, ContextMenuPortal, ContextMenuRadioGroup, ContextMenuRadioItem, ContextMenuSeparator, ContextMenuShortcut, ContextMenuSub, ContextMenuSubContent, ContextMenuSubTrigger, ContextMenuTrigger | For actions on what is under the pointer, such as a row, as a shortcut. |
| `components/copy-button.md` | CopyButton | For an identifier the user pastes elsewhere, such as a CUSIP, an ISIN or a trade's id, beside it in a table, a DescriptionList or a detail's header. for an action with a word, Button. |
| `components/date-time.md` | DateTime | For a date, a time or an instant as the API sends it, in New York time unless `zone` names another. |
| `components/description-list.md` | DescriptionItem, DescriptionList | For a detail page's facts, such as a bond's coupon, maturity and issuer, or an order's fields once placed; for a figure with its change, StatCard. |
| `components/dialog.md` | Dialog, DialogClose, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogOverlay, DialogPortal, DialogTitle, DialogTrigger | For a short task that holds the user before they go back to the page, such as editing a position. |
| `components/dropdown-menu.md` | DropdownMenu, DropdownMenuCheckboxItem, DropdownMenuContent, DropdownMenuGroup, DropdownMenuItem, DropdownMenuLabel, DropdownMenuPortal, DropdownMenuSeparator, DropdownMenuShortcut, DropdownMenuSub, DropdownMenuSubContent, DropdownMenuSubTrigger, DropdownMenuTrigger | For actions behind a button, such as a row's. |
| `components/empty.md` | Empty, EmptyContent, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle | For a page or a panel with nothing to show yet, saying why and what to do next. |
| `components/error-alert.md` | ErrorAlert, ErrorAlertAction | For a query's or an API's error on the page, with a retry, or for a form's refusal above its button, with the page's own action where it has one. |
| `components/field.md` | Field, FieldContent, FieldDescription, FieldError, FieldGroup, FieldLabel, FieldLegend, FieldSeparator, FieldSet, FieldTitle | For every form control that has a label, a description or an error: it lays them out and marks the field invalid. |
| `components/form-error-summary.md` | FormErrorSummary, SummaryFieldError | At the top or bottom of multi-section order tickets or settlement forms when submit validation fails. |
| `components/hover-card.md` | HoverCard, HoverCardContent, HoverCardTrigger | For a preview of what a link leads to, such as an issuer's summary on its name. |
| `components/input.md` | Input | For a line of text, such as a name or a CUSIP. |
| `components/input-group.md` | InputGroup, InputGroupAddon, InputGroupButton, InputGroupInput, InputGroupText, InputGroupTextarea | For an input with an icon, a unit, text or a button inside its outline, such as a search box with its icon. |
| `components/kbd.md` | Kbd, KbdGroup | For a key or keys in text or a tooltip, such as Ctrl+K. |
| `components/label.md` | Label | For naming a control outside a Field, such as a Checkbox or a Switch beside its text. |
| `components/metric-strip.md` | Metric, MetricStrip | For several figures seen at once, such as a portfolio's market value, DV01, yield and duration over its positions, or a trade's figures in its detail. |
| `components/multi-select.md` | MultiSelect, MultiSelectOption | For choosing several of a short list the page holds, such as books, desks or currencies. |
| `components/native-select.md` | NativeSelect, NativeSelectOptGroup, NativeSelectOption | For a short list of options where the browser's own control serves, such as on a touch screen. |
| `components/num.md` | Bps, Money, Num, Pct, Price32 | For a number on a page, rounded once by the formatter. |
| `components/page.md` | Page | For every page an app's route shows inside AppShell: the shell keeps the sidebar and breadcrumbs, the page its header and content. |
| `components/pagination.md` | Pagination, PaginationContent, PaginationEllipsis, PaginationItem, PaginationLink, PaginationNext, PaginationPrevious | Keep the page in the address with `pageSearchSchema` and give each link the router's `Link`. |
| `components/pagination-search.md` | PageSearch, PageSearchOptions, PageSearchSchema, pageSearchSchema, usePageSearch | For the route of a page whose rows the API sends a page at a time, as its `validateSearch`; the page reads it with `usePageSearch`. |
| `components/popover.md` | Popover, PopoverContent, PopoverDescription, PopoverHeader, PopoverTitle, PopoverTrigger | For a short form or details anchored to their trigger, such as a filter's options. |
| `components/progress.md` | Progress, ProgressIndicator, ProgressLabel, ProgressTrack, ProgressValue | For a task whose share done is known, such as an upload. |
| `components/query-state.md` | QueryLike, QueryState | For every state of a query's data in one place: loading, waiting, failed, empty and stale. |
| `components/radio-group.md` | RadioGroup, RadioGroupItem | For one choice of a few, about two to five, that should all show at once. |
| `components/route-breadcrumbs.md` | RouteBreadcrumbs | AppShell shows one in its header; use it alone only in a layout of the app's own. |
| `components/scroll-area.md` | ScrollArea, ScrollBar | For a region of fixed height that scrolls its content, such as a long list in a popover, with the theme's thin scrollbar. |
| `components/section-header.md` | SectionHeader | For the title over a row of cards or a panel within a Page, such as "Positions" over the positions' cards. |
| `components/select-root.md` | Select | For one choice from a list the page holds, short enough to scan. |
| `components/separator.md` | Separator | For a line between groups of content, such as in a toolbar or a card. |
| `components/sheet.md` | Sheet, SheetClose, SheetContent, SheetDescription, SheetFooter, SheetHeader, SheetTitle, SheetTrigger | For a form or details beside the current page, from one edge, such as a trade's detail. |
| `components/shortcuts.md` | ShortcutProvider, ShortcutScope | AppShell holds one; wrap the routes in one only in an app without the shell. |
| `components/sidebar-menu.md` | SidebarMenu, SidebarMenuAction, SidebarMenuBadge, SidebarMenuItem, SidebarMenuSkeleton, SidebarMenuSub, SidebarMenuSubButton, SidebarMenuSubItem | For a sidebar of links built by hand. |
| `components/skeleton.md` | Skeleton | For content still loading, in the shape of what will show. |
| `components/slider.md` | Slider | For a value or a range on a scale where the position matters more than the exact figure, such as a threshold. |
| `components/spinner.md` | Spinner | For an action or a load under way whose length is unknown, such as a Button's while it submits. |
| `components/stat-card.md` | StatCard, StatChange, StatComparison | For a KPI at the top of a dashboard or a page; `size="sm"` for a row of many. |
| `components/status-dot.md` | StatusDot | For a status that should stand out, use Badge; for a message, Alert. |
| `components/switch.md` | Switch | For a setting that takes effect at once, such as showing closed positions. |
| `components/table.md` | Table, TableBody, TableCaption, TableCell, TableFooter, TableHead, TableHeader, TableRow | For a table drawn by hand, of a few rows with no sorting or selection. |
| `components/tabs.md` | Tabs, TabsContent, TabsList, TabsTrigger | For panels of one subject shown one at a time, such as a security's summary, cash flows and history. |
| `components/text-link.md` | TextLink | For a link within text or in a table's cell: to a page of the app as `<TextLink render={<Link to="/bonds/$security" params={{ security }} />}>`, or elsewhere by `href`. |
| `components/textarea.md` | Textarea | For text of several lines, such as a trade's comment. |
| `components/toast.md` | Toast, ToastAction, ToastClose, ToastContent, ToastDescription, ToastPortal, ToastProvider, ToastTitle, ToastViewport, Toaster | Render it once, as BasisApp does, and raise a toast with `toast` for a passing message, such as "Trade booked". |
| `components/toggle.md` | Toggle | For a button that turns one thing on or off where it stands, such as a filter in a toolbar. |
| `components/toggle-group.md` | ToggleGroup, ToggleGroupItem | For a set of toggles of which one, or several with `multiple`, are on, such as a chart's period. |
| `components/toolbar.md` | Toolbar, ToolbarButton, ToolbarGroup, ToolbarSeparator | For a few buttons that belong together anywhere, use ButtonGroup; for menus, Menubar. |
| `components/tooltip.md` | Tooltip, TooltipContent, TooltipProvider, TooltipTrigger | For a short label of its trigger, such as an icon-only button's name and, through TooltipContent's `shortcut`, its keys. |
| `components/typed-confirm-dialog.md` | TypedConfirmDialog | For deleting or closing something with consequences, such as a book, a fund or a saved model. |
| `components/typography.md` | TypographyEyebrow, TypographyH1, TypographyH2, TypographyH3, TypographyH4, TypographyInlineCode, TypographyLead, TypographyList, TypographyMuted, TypographyP | For a page's title. |
| `components/unsaved-changes-guard.md` | UnsavedChangesGuard | For a form whose changes would be lost by leaving, such as a trade ticket half filled in. |
| `components/user-menu.md` | UserMenu | AppShell puts one in its sidebar's footer; use it alone only in a layout of the app's own, under BasisApp. |

## Colours

Only these names exist, after `bg-`, `text-` or `border-`. A shade such as `bg-red-600` draws nothing. A solid
red block is `bg-destructive text-destructive-foreground`; a quiet one is `bg-destructive-subtle text-destructive`.

background, foreground, card, card-foreground, muted, muted-foreground, secondary, secondary-foreground, accent, accent-foreground, primary, primary-foreground, border, edge, input, ring, disabled, overlay, destructive, destructive-foreground, destructive-subtle, success, success-foreground, success-subtle, warning, warning-foreground, warning-subtle, info, info-foreground, info-subtle, gain, loss, selection, highlight, chart-1, chart-2, chart-3, chart-4, chart-5, chart-6, chart-7, chart-8

## Icons

ArrowDownIcon, ArrowDownWideNarrowIcon, ArrowLeftIcon, ArrowRightIcon, ArrowUpDownIcon, ArrowUpIcon, ArrowUpNarrowWideIcon, ArrowUpRightIcon, CalendarIcon, ChartCandlestickIcon, ChartColumnIcon, ChartLineIcon, ChartPieIcon, ChartScatterIcon, CheckIcon, ChevronDownIcon, ChevronLeftIcon, ChevronRightIcon, ChevronUpIcon, ChevronsDownUpIcon, ChevronsLeftIcon, ChevronsRightIcon, ChevronsUpDownIcon, CircleCheckBigIcon, CircleCheckIcon, CircleExclamationPointIcon, CircleIcon, CircleXIcon, ClockIcon, Columns3Icon, CompassIcon, CopyIcon, DownloadIcon, EllipsisIcon, EllipsisVerticalIcon, ExpandIcon, ExternalLinkIcon, EyeIcon, EyeOffIcon, FunnelIcon, GaugeIcon, GripVerticalIcon, GroupIcon, IconProps, InboxIcon, InfoIcon, LandmarkIcon, LayoutDashboardIcon, LoaderCircleIcon, LogOutIcon, Maximize2Icon, MenuIcon, Minimize2Icon, MinusIcon, OctagonXIcon, PaletteIcon, PanelLeftIcon, PencilIcon, PinIcon, PlusIcon, RefreshCwIcon, SearchIcon, SettingsIcon, ShuffleIcon, SigmaIcon, SparklesIcon, SquarePenIcon, SunIcon, SunMoonIcon, TableIcon, TrashIcon, TrendingDownIcon, TrendingUpIcon, TriangleExclamationPointIcon, Undo2Icon, UploadIcon, UserIcon, UsersIcon, XIcon

## Other exports

Abbreviation, AmountBounds, AnyProblem, ApiError, ApiRequestInit, ApiResponse, BasisApp, BasisAppProps, ComboboxChip, ComboboxChips, ComboboxChipsInput, ComboboxCollection, ComboboxContent, ComboboxEmpty, ComboboxGroup, ComboboxInput, ComboboxItem, ComboboxLabel, ComboboxList, ComboboxSeparator, ComboboxTrigger, ComboboxValue, CommandDialog, CommandItem, CommandShortcut, CookieOptions, CssVariable, DatePicker, DatePickerProps, DateTimePart, DateTimeValue, Density, DescribeErrorOptions, DisplayFormat, DropdownMenuRadioGroup, DropdownMenuRadioGroupProps, DropdownMenuRadioItem, DropdownMenuRadioItemProps, ErrorDescription, ErrorType, FakeSignInOptions, FakeUser, FieldError as FieldError$1, FieldProblem, FormFields, Format, FormatError, FormatErrorReason, Formatter, HttpStatus, ModePreference, Motion, Negative, NetworkError, NumberFormat, NumberTextFormat, NumericValue, PaletteCommand, ParseResult, Preferences, PreferencesRoot, Problem, ResolvedMode, RouteEntry, SelectContent, SelectGroup, SelectItem, SelectLabel, SelectScrollDownButton, SelectScrollUpButton, SelectSeparator, SelectTrigger, SelectValue, Session, SessionChangeDetail, SessionEndedError, Shortcut, Sidebar, SidebarContent, SidebarContextProps, SidebarFooter, SidebarGroup, SidebarGroupAction, SidebarGroupContent, SidebarGroupLabel, SidebarHeader, SidebarInput, SidebarInset, SidebarMenuButton, SidebarProvider, SidebarRail, SidebarSeparator, SidebarTrigger, SignIn, SubmitErrors, SubmitToOptions, SubmittedForm, SuffixStyle, Suffixes, Telemetry, TelemetryAttributes, ThemeName, TimePrecision, ToastUndoOptions, TokenRenewal, TokenSource, User, ValidationProblem, WindowsClaims, WindowsSignInOptions, amountSchema, amountSuffixes, anonymousSignIn, apiFetch, apiPrefix, appDefaults, applyPreferences, arrowResponse, arrowStream, consoleTelemetry, createFormatter, createQueryClient, createToastManager, declaredDefaults, defaultClaims, defaultPreferences, defaultPreferencesAttribute, defaultZone, describeError, displayFormatMetadata, displayFormatSchema, errorsOnFields, fakeSignIn, fakeUser, fieldErrorSchema, fieldErrors, fieldName, focusFirstInvalidField, followPreferences, headScript, httpStatus, isApiError, isNetworkError, maxDecimals, nullText, numberText, outOfRangeText, parSuffixes, parseAmount, parsePreferences, pointerPath, preferencesCookie, problemSchema, rateSuffixes, readDisplayFormat, readPreferences, resolveMode, serializePreferences, sessionChangeEvent, setTokenSource, submitErrors, submitTo, themeChangeEvent, themeNames, toast, toastError, toastUndo, undefinedText, useComboboxAnchor, usePageCommands, useRouteEntries, useSession, useShortcut, useSidebar, useTelemetry, useToastManager, useUser, validationProblemSchema, windowsSignIn, writePreferences

Basis UI is MIT licensed. These pages are generated from its types by `templates/dashboard/reference.py`.
