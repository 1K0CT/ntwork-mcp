# Screenshot capture on a secondary monitor

Date: 2026-11-20
Host: Windows 11, VMware Workstation Pro 17.6.4 (build-24832109)

## Symptom

`vm_screenshot` occasionally returned only part of the guest desktop when the
VMware Workstation window was on the secondary monitor. The guest had a
2560x1440 display; the host-side `PrintWindow` PNG was 1721x975 and showed a
zoomed/cropped part of the guest instead of the full window.

## Test setup

- Primary display: DISPLAY5, 2560x1440, 100% scale.
- Secondary display: DISPLAY1, 2560x1440 physical / 1707x960 logical, 150% DPI.
- Workstation maximized on the secondary display.
- Guest: Windows 10 19041, 2558x1272 framebuffer.
- Guest capture: `vmrun captureScreen`, PNG 2558x1272, complete framebuffer.
- Host capture: top-level Workstation window, `PrintWindow(PW_RENDERFULLCONTENT)`.

## Root cause

The capturing process was not DPI aware. In that state:

- `GetWindowRect` returned the virtualized logical window rect: 1721x975.
- `PrintWindow` painted the physical window contents into the same bitmap:
  roughly 2582x1462.
- The bitmap therefore contained only the top-left part of the physical
  rendering, which looked like a zoomed/cropped screenshot.

After calling `SetThreadDpiAwarenessContext(PER_MONITOR_AWARE_V2)` in the capture
thread, the same window reported 2582x1462 and the top-level PrintWindow capture
was complete.

The VMware MKS child window (`MKSEmbedded`, `MKSWindow#0`) is an accelerated
surface. `PrintWindow` on that child returned false (blank), while
`CopyFromScreen` on the child worked. `PrintWindow` on the top-level Workstation
window with `PW_RENDERFULLCONTENT` worked after the DPI fix. This is a host
DPI/PrintWindow limitation, not a confirmed VMware internal bug; record the MKS
child behavior but do not rely on child PrintWindow.

## Comparison

| Backend | Size | Content | Works when guest auth/Tools unavailable |
| --- | --- | --- | --- |
| Guest `vmrun captureScreen` | 2558x1272 | Guest framebuffer only, no Workstation chrome | No |
| Host top-level PrintWindow (DPI fixed) | 2582x1462 | Complete Workstation window, including chrome/tabs | Yes |
| Host top-level PrintWindow (no DPI context) | 1721x975 | Cropped/zoomed (the reported bug) | Yes, but incomplete |
| Host MKS child PrintWindow | n/a | `PrintWindow` returns false | n/a |
| Host MKS child CopyFromScreen | 2558x1272 | Guest framebuffer visible on screen | Only if visible/unoccluded |

## Decision

- If the Workstation window is on a **non-primary monitor**, attempt the host
  top-level capture first and use guest capture as fallback.
- If the window is on the **primary monitor** or no Workstation window exists,
  keep guest capture first and host capture as fallback.
- Always set the capture thread to per-monitor-v2 DPI awareness before querying
  the window or calling `PrintWindow`.
- Keep the source in the tool result: `host Workstation window (secondary
  monitor)`, `guest (vmrun captureScreen)`, or the host/guest fallback reason.

## Verification

Debug-build MCP screenshot smoke on Win10_x64_22h2_sep with Workstation on the
secondary monitor:

```text
Source: host Workstation window (secondary monitor)
saved PNG: 2582x1462
```

The full image showed the complete guest desktop and taskbar; before the DPI
fix the same capture was cropped. The guest capture path remained available as
the fallback.
