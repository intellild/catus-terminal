# Catus — Agent Guide

## Documentation

- Before working on Lynx or Lynxtron, read [llms.txt](https://lynxjs.org/llms.txt)
  and the relevant official documentation. Check installed SDK types for exact APIs.
- See [apps/terminal/README.md](apps/terminal/README.md) for terminal application behavior and
  [libs/terminal-native/README.md](libs/terminal-native/README.md) for native architecture and interfaces.
- Before runtime debugging, load the official DevTool instructions:
  `pnpm --filter @catus/terminal exec agent-lynx skills get lynx-devtool` (or call `agent-lynx` directly
  if it is on PATH). If the first connection finds no clients, restart the
  DevTool-enabled app and run `agent-lynx list-clients` again.

## Project Layout

- `apps/terminal/src/app/`: ReactLynx UI, shared UI components and Effect atom state.
- `apps/terminal/src/main/desktop/`: Node.js host, preload and configuration persistence.
- `apps/terminal/src/shared/` and `apps/terminal/config/`: Shared schemas and bundled configuration defaults.
- `apps/terminal/locales/`: TOML translation resources; currently English only.
- `libs/terminal-native/`: Project-specific Rust/napi-rs crate with statically linked C++.
  Terminal computation, text rendering and platform adapters are separate modules;
  C++ follows the same shared/platform split. Native views currently support macOS.
- `apps/terminal/tests/`: Runtime E2E, Node integration tests and fixtures. UI unit tests live
  alongside the app.

## Development Conventions

- Use Conventional Commits for every commit: `<type>(<optional scope>): <description>`
  (for example, `feat(sftp): add file downloads` or `fix(ui): align tab controls`).
- Name TypeScript files and their directories in kebab-case (`session-actions.ts`,
  `components/tab-bar/`). `pnpm lint` enforces it with `unicorn/filename-case`;
  `__tests__` directories are exempt, but their files are still checked.

### Terminal UI and State

- Use `@lynx-js/react`, Lynx elements and `bind*` events. Browser DOM/BOM APIs
  are unavailable; call preload capabilities through `NativeModules.nodejs.exposed`
  only in background-thread logic, never during render or in Main Thread Scripts.
- Keep the layout skeleton renderable on the main thread. Put business regions
  behind `background-only` boundaries with pure UI fallbacks; presentation
  components use type-only business-state imports to keep business atoms out of
  the main bundle. SessionProvider is shared by both threads and imports only
  `@effect/atom-react/RegistryContext`; MTS creates an empty registry. Keep Node
  codec setup and business startup in BTS. Keep the same root Provider in both
  threads so the component tree has a consistent structure during hydration.
- Run business state and actions in the application-level Effect registry,
  independently of React. Hooks subscribe to region view atoms and dispatch
  commands; registry reset/dispose owns cancellation and resource cleanup.
- Store host profiles, tab ID lists and active tab IDs in a host atom
  family. Global host ordering stores IDs only; never infer membership by
  filtering all tabs. Tab data lives in its own family and TabItem subscribes by ID.
- tmux sessions belong to the machine, not the tab: opening a tmux tab attaches the most
  recent session (or `<tmuxPrefix>0` on an empty machine) and closing a tab only detaches.
  Session lists, attach targets, explicit kills and the count badge live in registry atoms
  (`state/tmux-sessions.ts`); components only subscribe and dispatch.
- Hosts and display preferences share one settings dialog opened from the sidebar
  (`components/settings/`). The host editor reuses the host form; new per-host options
  belong there, as with `tmuxPrefix`.
- Never import `effect` from a module the main thread renders. Effect's circular
  initialization leaves `Schema.make` undefined in the MTS bundle, so the MTS script
  aborts before registering snapshots (`TypeError: not a function` plus
  `Snapshot not found` in dev). Keep `ui/ContextMenu`, `ui/Dialog`, `ui/Popover` and
  `ui/Select` in BTS-only modules (`tab-bar/tab-actions.tsx`); shared modules such as
  `tab-bar/index.tsx` stay Effect-free even when their interactive child only renders
  in BTS.
- Compose layout and UI primitives through children, following shadcn conventions.
  Business components use wrappers in `apps/terminal/src/app/components/ui/`, including the
  official Lynx UI Input and Popover, rather than importing Lynx UI directly.
- Use `data-automation-id` for test locators. E2E uses `app.automation(id)`;
  keep host, tab and session IDs as business identifiers.
- Use Tailwind utilities, `cn` when merging class lists and cva for variants.
  Use plain className strings or expressions when no merging is needed. Keep
  conditional classes as complete literals and runtime values in CSS variables.
  The stylesheet contains only Tailwind directives, without handwritten selectors.
- Keep native window-control spacing consistent with the tab bar. Interactive
  elements inside draggable regions must use `[-x-app-region:no-drag]`.
- Validate configuration and save atomically. Rename an invalid existing
  config to a numbered `.bak` beside it, then write defaults; never discard it
  silently.
- Put UI copy in `apps/terminal/locales/en.toml` and use i18next interpolation/plurals. Resources
  are compiled and initialized synchronously for both Lynx runtimes. Use
  `useTranslation()` in components so language changes rerender them; direct
  `i18n.t()` is for non-React logic. i18next v24 needs the Intl polyfill.

### Terminal Native Code

- Keep terminal/grid computation independent of GPU and OS APIs. Platform-specific
  Rust and C++ code belongs in their respective `platform/` directories; only
  platform adapters include OS headers or handle native surfaces.
- JS allocates numeric `u32` session IDs; Rust rejects duplicates and reserves 0
  for an unbound view. Atom actions own session creation/deletion. React mounting
  does not own sessions; tab/host closure and registry disposal release them.
- Keep the terminal view mounted when switching tabs or showing loading/errors.
  Switch content through `terminal-id`; derive viewport dimensions from native
  layout callbacks. Do not add custom width/height or active props, or remount
  the view through React keys.
- Portable-pty read/write threads bridge to an async parser through channels;
  only the parser updates grids. Renders are event-driven: call
  `schedule_render` when the grid, terminal binding or layout changes. It requests
  one VSync-synchronized frame, keeps at most one pending UI render, and drops
  callbacks while UI is busy or the deadline expired. Do not add continuous JS or
  native RAF loops, global frame dispatch, frame queues, broadcasts or frame IDs.
- Drop expired or contended frames. Wait for submitted GPU work before returning
  borrowed platform buffers or presenting owned OSR surfaces, and present only
  completed frames within their deadline. Present owned surfaces through
  `Handle::present_surface` so Lynx marks the view dirty.
- Share the GPU device and glyph atlas globally. Hold the shared glyph lock
  through upload, submission and GPU completion. Cache invalidation must affect
  all renderers; closing or rebinding a view must not clear the atlas.
- Use `anyhow::Result` with `?` / `Context` internally; convert to `napi::Result`
  only at N-API boundaries and preserve the full error chain.
- SFTP uses ordinary SSH pipes and napi's Tokio runtime. Close connections
  explicitly and retain drop cleanup. Preload owns native connections and exposes
  serializable N-API operations; ContextBridge cannot return methods closing over
  a native connection. Only file dialogs and scp transfers belong in main.
- Native components share one package. When adding components, update CMake
  sources, Lynx registration and element types. Do not hand-edit generated API types.

## Commands and Verification

Use pnpm and the Node.js versions declared in `package.json`.

| Task | Command |
| --- | --- |
| Install / develop | `pnpm install` / `pnpm dev` |
| Build application / native | `pnpm build` / `pnpm build:native` |
| TypeScript | `pnpm tsc` |
| Format / lint | `pnpm format:check` / `pnpm lint` |
| UI and Node unit tests | `pnpm test:unit` |
| Rust fmt and clippy | `pnpm check:rust` |
| N-API integration tests | `pnpm test:napi` |
| Runtime E2E | `pnpm test:e2e` |

- Keep formatting/lint configuration in `rstack.config.ts`. TypeScript uses
  separate referenced projects for UI, desktop and tools; keep their types isolated.
- Runtime acceptance uses Rstest and Lynx DevTool DOM/Input plus
  `view.takeScreenshot`, not computer-use screenshots or OS UI observations.
- E2E defaults to windowless mode with isolated configuration and a fake PTY.
  Close existing Catus apps first. macOS Metal and an awake display are required;
  locked-screen/displayless CI is not verified.
- `pnpm build:native` only refreshes `libs/terminal-native/dist`. `pnpm build` copies it to
  `apps/terminal/dist/desktop/.lynxtron/native/`, which is what the app and direct
  `pnpm --filter @catus/terminal exec rstest` E2E runs load. After a native-only build, run `pnpm build`
  (or use `pnpm test:e2e`, which does the full build) before trusting runtime
  results; otherwise the test exercises the previous binary.
- A clean `pnpm dev` start logs no `snapshotPatchApply failed` / `Snapshot not found`.
  If it does, an MTS-rendered module imports `effect`: move the component that needs
  it into a BTS-only module and import it only from a `background-only` region.
- Screenshot baselines remain gitignored until the UI stabilizes. Generate/update
  them explicitly with `pnpm test:e2e:update` and inspect the images; never update
  baselines merely to hide a failure. Artifacts are under `apps/terminal/.tmp/e2e/artifacts/`.
