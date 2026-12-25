# Patched gpui-pre-wgpu 0.3.12

This is the published `gpui-pre-wgpu` 0.3.12 (Apache-2.0, Zed's `gpui_wgpu` from [zed-industries/zed](https://github.com/zed-industries/zed)), patched so the window opens sooner. The root `Cargo.toml` swaps it in with `[patch.crates-io]`, so `gpui-kit` builds against it.

To see the patch, diff this folder against the pristine crate:

```sh
diff -ru ~/.cargo/registry/src/*/gpui-pre-wgpu-0.3.12/src vendor/gpui-pre-wgpu/src
```

## What changed

- **Vulkan before OpenGL** (`WgpuRenderer::first_context`, `WgpuContext::vulkan_instance`): the first window looks for a GPU on Vulkan alone, and loads the OpenGL drivers only when no hardware GPU there can draw the window. Upstream always loads both. A machine with only software rendering takes the upstream path.
- **Early driver load** (`WgpuContext::preload`): `main` calls it so the Vulkan drivers load on a thread while the app sets itself up. The first window takes the instance it made. That instance has no display, so `create_surface` takes the window's display handle.
- **Pipelines side by side** (`WgpuRendererCore::create_pipelines`): each pipeline is built on its own thread, because each one compiles its shaders.

Measure with `scripts/perf` (`first_frame_ms`), warm and after dropping the page cache.

## On a gpui-kit bump

Copy the new version over this folder, re-apply the three changes, and change the version of `gpui-pre-wgpu` in the root `Cargo.toml` to the one `gpui-kit` asks for. Cargo warns that the patch is unused when the versions differ, and then the app and `gpui-kit` no longer share the crate.
