// Builds the dashboard the daemon serves at /ui, into build-web/. The variable is
// set here because npm scripts cannot set one the same way on every platform.
process.env.LMFORGE_UI_TARGET = 'web';
const { createBuilder } = await import('vite');
// As `vite build` does it. `build()` alone leaves out the adapter, which writes build-web/.
const builder = await createBuilder();
await builder.buildApp();
