# Research: Making LowLab's "Full-Spectrum & Profile" Section Easier to Use

**Date:** 2026-12-23  
**Question:** *How can we make the `Full-Spectrum & Profile` section in Develop easier to use?*  
**Scope:** Grounded in `lowlab`'s repository docs, ADRs, and Rust source code (`code/src/ui/develop.rs`, `code/src/pipeline/color.rs`, `code/src/pipeline/preview.rs`, `code/src/core/sidecar.rs`, `code/src/core/presets.rs`, `code/src/ui/app.rs`, `code/src/ui/library_dialogs.rs`), alongside first-party documentation from established RAW processors (darktable, RawTherapee, Adobe Lightroom Classic / Camera Raw, Capture One) and primary infrared/full-spectrum conversion workflow guides (Kolari Vision, LifePixel).

---

## 1. Executive Verdict

**LowLab's underlying full-spectrum color math is already right — the friction is almost entirely in how the UI exposes pipeline internals instead of matching how full-spectrum photographers actually work.**

Today, `Full-Spectrum & Profile` (`code/src/ui/develop.rs:1721-1802`) is a collapsed technical drawer inside Step 2 (`Exposure & WB`) exposing three raw engine knobs — `Color Profile`, `WB Slider Range`, and `Channel Multipliers (R / G / B)` — with zero tooltips, a jarring value-jump when toggling `Standard` ↔ `Wide`, two subtly different WB reset buttons, no per-camera defaults, no granular WB/Profile batch-paste, and a hard split between Step 2 (profile + WB) and Step 3 (`Channel Mixer` / `R ↔ B Swap`).

To make it genuinely effortless while staying faithful to LowLab's core principles (*simplicity over feature completeness*, *preset-first*, *minimal user effort*, *small maintainable codebase* — `project/PROJECT.md:27-35`, `code/AGENTS.md:19-34`), the redesign should follow **three concrete pillars**:

1. **Fix the immediate traps and jargon (Quick Wins):** Add plain-language labels and tooltips, eliminate the `Standard ↔ Wide` image jump (either by rescaling on switch or replacing the toggle with a progressive/non-linear WB slider curve), reconcile the conflicting `Custom ×` / `As Shot` resets and `0.05..=16.0` vs `0.01..=64.0` gain bounds, stop lighting up the `Full-Spectrum & Profile •` dot on normal visible-light pipette clicks, and surface silent no-op states (missing LibRaw matrix or active Film Negative inversion).
2. **Match the real IR mental model (Workflow Redesign):** Promote a compact 1-line `Color Profile` row *above* White Balance (matching the real pipeline order: *Profile → WB*), add a **1-click Full-Spectrum quick-start** (sets `Raw Sensor` + wide WB + activates Pipette, analogous to Step 1's `Film Negative` auto-analyze), split **`White Balance & Profile`** from **`Exposure & Tone`** in Library `Paste Adjustments`, and add **"Set as default for [Camera Model]"** so dedicated full-spectrum bodies require **zero** per-photo setup.
3. **Bridge Step 2 and Step 3 cleanly for Phase 7.1 IR Presets:** Keep `DECISIONS.md`'s strict preset boundary (presets own Steps 3 & 5 only), but let IR presets carry an optional non-destructive profile hint so applying a Phase 7.1 false-color preset while `Camera Default` is active offers a 1-click `[Switch to Raw Sensor]` action instead of silently producing clamped, muddy IR colors.

---

## 2. Where `lowlab` Stands Today

Verified directly from project documentation and `code/src/`:

### Project Philosophy & Full-Spectrum Commitment
- **Explicit target audience:** `project/PROJECT.md:17-25` explicitly prioritizes users of **full-spectrum converted cameras** (*"give them a great experience"*) and establishes two architectural invariants (`project/DECISIONS.md:226-247`):
  1. White balance is built on **channel-level multipliers**, never locked to Kelvin/tint presets.
  2. Camera→working color matrices are **swappable/configurable**, never hardcoded assumptions.
- **Upcoming milestone synergy:** `project/ROADMAP.md:39` puts **Phase 7.1 — Full-Spectrum / IR Built-in Presets & Preset Cleanup** next in the execution plan (false-color channel-swap grades, high-contrast IR B&W, Aerochrome-inspired looks). Making Step 2's full-spectrum UX effortless is a direct force multiplier for Phase 7.1.

### Current Pipeline & Color-Space Order
From `code/src/core/loader.rs:412-426` and `code/src/pipeline/preview.rs:451-497`:
1. **LibRaw decode:** Outputs untouched camera-linear `f32` RGB (`output_color = 0`, `gamm = [1, 1]`, `no_auto_bright = 1`, `use_camera_wb = 0`, `use_camera_matrix = 0`).
2. **Step 1 (`Technical`):** Lens corrections, dust/blemishes, crop/straighten, and optional Step 1d `Film Negative` optical-density inversion (`code/src/pipeline/negative.rs:1-46`).
3. **Step 2 (`Exposure & WB` — `apply_normalization_stage`):**
   - **White Balance (`code/src/pipeline/color.rs:108-146`):** Starts from `custom_wb.unwrap_or(camera_wb)`, normalizes by `max(R, G, B)` for highlight headroom (`normalize_white_balance_multipliers`, `color.rs:68-76`), then multiplies by luminance-normalized relative `Temperature` and `Tint` offsets (`-100..=100`). `WbRange::Standard` spans `±0.60 / ±0.25` stops; `WbRange::Wide` spans `±2.00 / ±1.00` stops (`color.rs:129-132`).
   - **Color Matrix (`code/src/pipeline/color.rs:150-155, 261-275`):** Applies `CameraDefault` (LibRaw's `data.color.rgb_cam`, falling back to `ColorMatrix::IDENTITY` when missing — e.g. Nikon Z 8, `project/DECISIONS.md:274`) or `RawSensorIdentity` (`ColorMatrix::IDENTITY`). Negative out-of-gamut outputs from `rgb_cam` are clamped to `0.0` (`color.rs:270-272`).
   - **Negative override (`code/src/pipeline/preview.rs:456-476`):** When Step 1d `Film Negative` is active, `apply_normalization_stage` ignores `camera_wb` (substituting `[1.0, 1.0, 1.0]`) and ignores `normalization.color_profile` (forcing `ColorMatrix::IDENTITY`).
4. **Step 3 (`Color Grading` — `apply_color_grading_stage`):** Runs **3a. Channel Mixer** (`R ↔ B Swap`, `R ↔ G`, `G ↔ B`, plus 3×3 additive offsets, `code/src/pipeline/grade.rs:26-59`, `code/src/core/sidecar.rs:679-733`) first so swapped channels feed cleanly into 8-band HSL, Vibrance/Saturation, Split Toning, and Tone Curves.

### Current UI Surface (`code/src/ui/develop.rs:1650-1804`)
Inside Step 2 (`Exposure & WB`), under the `White Balance` heading:
- Header row: `White Balance`, optional `Custom ×` reset button (when `wb_custom_mul.is_some()`), and the **WB Pipette** icon toggle (`develop.rs:1655-1691`). Clicking in the viewport (`code/src/ui/wb_overlay.rs:1-151`) samples a `5×5` 20%-trimmed mean from the worker's `post_step1` camera-linear buffer (`pipeline/color.rs:163-220`), writes `wb_custom_mul = Some(multipliers)` (green-normalized, clamped to `0.01..=64.0`), resets `wb_temperature = 0.0` and `wb_tint = 0.0`, and prints raw floats in the footer (`code/src/ui/app.rs:385-413`).
- `Temperature` and `Tint` gradient sliders (`-100..=100`, `develop.rs:1694-1719`).
- Collapsible header `Full-Spectrum & Profile` (`default_open(false)`, appends `•` when `color_profile != CameraDefault || wb_range != Standard || wb_custom_mul.is_some()`, `develop.rs:1723-1734`) containing:
  1. `Color Profile`: two chips — `Camera Default` and `Raw Sensor (Full-Spectrum)`.
  2. `WB Slider Range`: two chips — `Wide` and `Standard` (right-aligned).
  3. `Channel Multipliers (R / G / B)` + conditional `As Shot` button + three logarithmic sliders (`Red Gain`, `Green Gain`, `Blue Gain`, hardcoded `0.05..=16.0`, `develop.rs:1883-1915`).

---

## 3. Concrete Friction Points & Edge Cases Discovered

Auditing the code against real full-spectrum workflows reveals **five clusters of usability friction** (including several concrete behavioral bugs):

### A. Mental Model & Jargon Gaps
| Friction Point | Evidence in Code | User Impact |
|---|---|---|
| **Zero tooltips or guidance** | `code/src/ui/develop.rs:1735-1802` has no `.on_hover_text(...)` on any control inside `Full-Spectrum & Profile` (unlike Step 1's `Film Negative` at `develop.rs:820-885` or `Blemish` at `1468-1590`). | Users don't know *what* `Raw Sensor (Full-Spectrum)` changes, *why* `Camera Default` breaks IR false color, or *whether* to touch `WB Slider Range` vs `Red/Green/Blue Gain`. |
| **Inverted visual order vs. pipeline order** | `Color Profile` sits *below* `Temperature`/`Tint` inside a collapsed drawer (`develop.rs:1733-1750`), even though Lightroom Classic, Capture One, and IR guides all treat **Profile selection as Step 0 before White Balance**. | Users drag `Temperature`/`Tint` or click the WB Pipette while `Camera Default` (`rgb_cam`) is still active; `rgb_cam`'s negative off-diagonal terms clamp boosted IR channels to `0.0` (`color.rs:270-272`), producing muddy or posterized colors until the user discovers the hidden drawer. |
| **Misleading active-dot (`•`)** | `fs_active` includes `normalization.wb_custom_mul.is_some()` (`develop.rs:1723-1725`). | Using the normal WB Pipette on an ordinary visible-light portrait lights up `Full-Spectrum & Profile •`, falsely signaling that full-spectrum settings were modified. |

### B. WB Slider & Gain Interaction Traps (Bugs / Surprises)
1. **Violent image jump on `Standard ↔ Wide` toggle (`develop.rs:1758-1763`, `color.rs:129-132`):**
   `wb_temperature` and `wb_tint` are stored as raw `-100..=100` percentages, not stops. When a photographer drags `Temperature` to `-100` in `Standard` (`-0.60` stops), realizes they need more range, and clicks `Wide`, the slider stays at `-100` and **instantly jumps 3.33× to `-2.00` stops** (and `Tint` jumps **4×** from `±0.25` to `±1.00` stops). Switching back to `Standard` snaps the color cast back abruptly.
2. **Stale / decoupled `Red / Green / Blue Gain` sliders (`develop.rs:1790-1801`):**
   The gain sliders display only `wb_custom_mul` (the base), completely ignoring `wb_temperature` and `wb_tint` stacked on top (`color.rs:114-144`). Moving `Temperature` leaves `R/G/B Gain` frozen; dragging `Red Gain` leaves any existing `Temperature`/`Tint` silently multiplying on top of it, making manual channel tuning unpredictable.
3. **Redundant 3rd gain slider + unexpected brightness shifts (`color.rs:68-76, 114`):**
   Because `normalize_white_balance_multipliers` divides `[R, G, B]` by `max(R, G, B)`, WB multipliers only have **two degrees of freedom** (`R/G` and `B/G`). Exposing an independent `Green Gain` slider creates a phantom degree of freedom (doubling all three sliders is a no-op), and dragging any gain past the current max darkens the other two channels rather than preserving luminance as `Temperature`/`Tint` do (`color.rs:139`).
4. **Sudden `-1` to `-3 EV` preview darkening after IR Pipette click (`color.rs:75, 114, 435-456`):**
   In a typical 590nm/720nm RAW where camera-linear foliage is `R = 0.80, G = 0.16, B = 0.08`, the pipette computes green-normalized `[0.20, 1.00, 2.00]`, which `normalize_white_balance_multipliers` scales by `1 / 2.0` to `[0.10, 0.50, 1.00]`. This protects highlight headroom (good engineering), but drops visible image luminance by `~1.5–3.0 EV` compared to as-shot, with no visual explanation or optional exposure compensation.
5. **Hardcoded slider range mismatch (`develop.rs:1886-1887` vs `sidecar.rs:44-45`):**
   The sidecar schema and pipette permit `WB_MUL_MIN..=WB_MUL_MAX` (`0.01..=64.0`), but `wb_gain_slider` hardcodes `0.05..=16.0`. On deep 720nm/850nm/UV shots where the pipette computes a Blue gain `> 16.0` or Red gain `< 0.05`, the slider pegs at the edge and silently clamps the multiplier if touched.
6. **Two conflicting WB reset buttons (`develop.rs:1677-1689` vs `1776-1786`):**
   - `Custom ×` (top of White Balance) resets `wb_custom_mul = None`, `wb_temperature = 0.0`, and `wb_tint = 0.0`.
   - `As Shot` (inside `Full-Spectrum & Profile`) clears *only* `wb_custom_mul = None`, leaving `wb_temperature` and `wb_tint` active.

### C. Split Workflow & Repetitive Setup Across a Shoot
- **Two collapsed drawers in two separate Develop Steps:** A standard 590nm/720nm false-color edit requires opening `Full-Spectrum & Profile` (`default_open(false)`) in **Step 2**, picking WB, navigating to **Step 3 (`Color Grading`)**, and opening `Channel Mixer` (`default_open(false)`, `develop.rs:2022-2031`) to click `R ↔ B Swap`.
- **Zero per-camera memory:** Full-spectrum conversions are hardware modifications to a specific camera body. Today, opening 150 RAWs from a converted Sony A6000 or Nikon Z6 forces repeating `Raw Sensor` + `Wide` WB on every single file.
- **Coarse Library `Paste Adjustments` (`code/src/ui/library_dialogs.rs:125-137`, `code/src/core/sidecar.rs:1937-1962`):** While Step 1 already splits into 4 granular paste checkboxes (`negative`, `lens`, `crop`, `spots`), Step 2 is a single all-or-nothing `normalization` checkbox. A photographer **cannot** copy/paste *White Balance & Color Profile* from one 590nm reference shot across 80 images without overwriting each image's individual Exposure, Highlights, Shadows, and Contrast.
- **Missing WB Pipette keyboard ergonomics:** Unlike Lightroom Classic, Capture One, and RawTherapee (`W` key), LowLab has no keyboard shortcut to toggle the WB Pipette (`code/src/ui/app.rs:4259-4360`), and `wb_overlay.rs` provides neither a hover RGB preview nor a clipped-channel warning when sampling blown red IR highlights.

### D. Silent No-Op Edge Cases
- **Cameras absent from LibRaw 0.21.3's matrix table:** As verified in Phase 0 (`project/DECISIONS.md:274`), cameras such as Nikon Z 8 have no `rgb_cam` entry in LibRaw 0.21.3 and silently fall back to `ColorMatrix::IDENTITY` (`pipeline/color.rs:34-61`). For those files, `Camera Default` and `Raw Sensor (Full-Spectrum)` are identical, yet the UI renders both chips as distinct choices with no hint.
- **Active Step 1d `Film Negative` inversion (`pipeline/preview.rs:456-476`):** When `technical.negative.is_active()` is true, `apply_normalization_stage` forces `ColorMatrix::IDENTITY` and `[1.0, 1.0, 1.0]` base WB, yet `show_normalization_step` (`develop.rs:1650`) does not know `negative_inverted` is active and lets the user toggle `Color Profile` with zero visible effect.
- **Non-RAW display images (JPEG/PNG/TIFF):** Handled cleanly (`develop.rs:254-264` displays `"Adjustments are available for RAW files only."`), so no broken controls leak onto display images.

### E. Architectural Tension with Upcoming Phase 7.1 (IR Built-in Presets)
`project/DECISIONS.md:575-577` establishes that **Presets strictly own Steps 3 & 5** (`ColorGradingState` + `EffectsState`), so swapping creative looks never overwrites per-photo Step 2 exposure or white balance. However, `project/ROADMAP.md:39` schedules curated **Full-Spectrum / IR built-in presets** next (`Phase 7.1`). Because `ColorProfile` lives in Step 2 (`NormalizationState`), a user who clicks a Phase 7.1 *"590nm False Color"* or *"Aerochrome"* preset without first discovering Step 2's collapsed `Raw Sensor (Full-Spectrum)` toggle will still have LibRaw's visible-light IR-cut `rgb_cam` matrix corrupting the preset's colors underneath.

---

## 4. How Established RAW Editors & IR Workflows Solve This

### Real-World Full-Spectrum Photographer Mental Model (Kolari Vision & LifePixel Primary Guides)
Primary workflow documentation from the two largest conversion vendors (**Kolari Vision** and **LifePixel**) shows that full-spectrum photographers think in **filter / wavelength workflows**, not raw pipeline parameters:

| Filter / Conversion | Typical Optical Goal | White Balance Target | Color Matrix / Profile Need | Channel Swap? |
|---|---|---|---|---|
| **Hot Mirror (UV/IR Cut)** | Normal visible-light photography on a full-spectrum body | Normal neutral / Daylight / As Shot | Standard camera matrix (`Camera Default`) | No |
| **550nm / 590nm / 665nm ("Super Color")** | Vivid false color (blue skies + golden/yellow or amber foliage) | Neutral gray card, clouds, asphalt, or foliage (depends on look) | Must bypass or extend standard IR-cut profile/WB limits | **Yes (`R ↔ B Swap`)** + HSL tuning |
| **720nm (Standard IR)** | Classic white/cream foliage + muted blue skies, or crisp B&W | Green grass / foliage (or neutral gray) | Bypass standard IR-cut matrix + wide WB range | **Yes (`R ↔ B Swap`)** for color; optional for B&W |
| **850nm+ (Deep IR)** | Pure high-contrast monochrome (black skies, glowing white foliage) | Neutralize cast for clean channel luma | Raw sensor / monochrome | **No** (desaturate / B&W mix) |
| **IR Chrome (Aerochrome emulation)** | Direct-to-red foliage + blue skies without channel swap | Neutral gray card / white balance target | Bypass IR-cut WB limits; specialized color/HSL shifts | **No** (direct red foliage) |
| **UV-Pass (e.g., 330–390nm)** | False-color ultraviolet (heavy violet/magenta cast) | PTFE / neutral gray target; extreme Red/Blue ratios | Must bypass visible-light `rgb_cam` + very wide WB | Optional / custom mix |

**Key takeaway from both vendors:** The #1 pain point in mainstream editors (especially Adobe Lightroom Classic / Camera Raw) is that standard 2000K temperature floors and IR-cut matrices fail to neutralize IR RAWs, forcing photographers to build and install custom `.dcp` profiles via the Adobe DNG Profile Editor just to unlock enough WB travel. **LowLab already eliminates that entire `.dcp` workaround natively via `RawSensorIdentity` + unbounded linear WB pipette + `Wide` WB range** — it just hides that superpower behind opaque engineering labels.

### Comparative Primary-Source Matrix (Established RAW Editors)

| Application | Profile / Matrix UX | White Balance & Extended Range UX | Channel Swap / IR Integration | Per-Camera Defaults | Primary UX Lesson for `lowlab` |
|---|---|---|---|---|---|
| **darktable** | Separate `input color profile` module; `white balance` module (`camera reference` D65) feeds `color calibration` (CAT) | `color calibration` supports `adaptation: none (bypass)` or `illuminant: same as pipeline (D50)` for IR/non-standard spectra; `white balance` allows direct RGB multipliers | `color calibration` unifies CAT + RGB Channel Mixer tabs in one module | **Auto-apply module presets** by EXIF camera make/model/lens (`docs.darktable.org`) | Auto-applying defaults by camera model is huge for dedicated IR bodies — **but** darktable's 3-module color split (`white balance` + `input color profile` + `color calibration`) is notoriously steep to learn; LowLab must stay far simpler. |
| **RawTherapee** | `Color Management` → `Input Profile`: `No profile`, `Camera standard`, `Auto-matched camera profile`, or custom `.dcp`/`.icc` | `White Balance` spans **1500K–50,000K+**, Spot WB (`W` shortcut) with configurable sample box size, Auto WB (`itcwb`), Custom mode | Separate `Channel Mixer` under Color tab (100→0 / 0→100 manual R/B sliders) | Dynamic Profile Rules (auto-apply `.pp3` by camera model, ISO, lens) | Wide native WB range + `W` shortcut for Spot WB + `No profile` bypass make IR possible without external tools, though manual `Channel Mixer` sliders are slower than LowLab's 1-click `R ↔ B Swap`. |
| **Adobe Lightroom Classic / Camera Raw** | Prominent **Profile** dropdown + visual **Profile Browser** right at the *top* of the Basic panel, *above* Temperature/Tint | Eyedropper (`W`) + Temp/Tint, **but** 2000K floor breaks IR shots unless a custom IR DNG profile is installed via DNG Profile Editor | No native Channel Mixer in Lightroom Classic (requires Photoshop round-trip or custom profile LUTs) | **Raw Defaults → Override global setting for specific cameras** (by camera model or serial number, `helpx.adobe.com`) | Placing **Profile above White Balance** establishes the right mental model immediately, and per-camera Raw Defaults remove repetitive clicks for converted bodies. |
| **Capture One** | Dedicated **Base Characteristics** tool (`ICC Profile` + `Curve`) with explicit pipeline foundation role | WB tool with Eyedropper (`W`), Kelvin/Tint, and Skin Tone / Auto WB | No direct R↔B channel mixer in Base Characteristics; relies on Color Editor / custom ICC | **`...` Action Menu → "Save as Defaults for [Camera Model]"** right inside the tool (`support.captureone.com`) | Putting *"Save as Default for [Camera]"* directly in the panel menu is drastically more discoverable than burying it in global Preferences. |
| **`lowlab` (Current)** | Collapsed inside Step 2 `Full-Spectrum & Profile`: `Camera Default` vs `Raw Sensor (Full-Spectrum)` (no tooltips) | Pipette (no `W` key, unbounded `5×5` linear sample) + relative Temp/Tint + manual `Standard`/`Wide` range toggle + 3 raw `R/G/B Gain` sliders (`0.05..=16.0`) | 1-click `R ↔ B Swap` in Step 3 `Channel Mixer` (also collapsed by default) | **None** | LowLab already beats Lightroom Classic on native IR math (unbounded linear pipette, matrix bypass, built-in 1-click `R ↔ B Swap`), but buries and fragments the UX. |

---

## 5. Actionable, Prioritized UX Ideas for `lowlab`

Evaluated strictly against LowLab's core principles (`PROJECT.md:27-35`, `code/AGENTS.md:19-34`): **simplicity over feature completeness**, **preset-first**, **minimal user effort**, **small maintainable codebase**.

---

### Tier 1 — Quick Wins (Zero Sidecar Schema Change, Minimal Code, Immediate Clarity)

#### 1. Eliminate the `Standard ↔ Wide` Image Jump (or Remove the Toggle Altogether)
- **Option 1A (Lowest risk, ~15 LOC):** When switching `WbRange` between `Standard` and `Wide` in `code/src/ui/develop.rs:1758-1763`, rescale `wb_temperature` and `wb_tint` proportionally (`Standard → Wide`: multiply temp by `0.6 / 2.0 = 0.30` and tint by `0.25 / 1.0 = 0.25`; `Wide → Standard`: multiply by `2.0 / 0.6` and `1.0 / 0.25`, clamped to `±100`). Result: clicking `Wide` when pegged at `-100` smoothly moves the thumb to `-30` with **zero visual jump**, immediately unlocking `-31..-100` of extra range.
- **Option 1B (Cleaner long-term simplification — recommended if sidecar bump/compat is acceptable):** Replace the manual `Standard` / `Wide` toggle with a **single progressive (non-linear) slider response** (e.g., fine precision near `0` matching `Standard` inside `[-60, +60]`, smoothly accelerating to `±2.0 / ±1.0` stops toward `±100`), or keep `WbRange` in the sidecar for backward compatibility while **auto-promoting** to `Wide` (with rescaling) whenever a user uses a full-spectrum quick-start or pushes past `±100`.
- **Why it fits LowLab:** Removes a confusing technical mode switch and fixes an outright surprise jump.

#### 2. Plain-Language Copy, Tooltips & Silent-No-Op Transparency
- Add concise `.on_hover_text(...)` tooltips to every control in `Full-Spectrum & Profile`:
  - **Camera Default:** *"Standard visible-light color matrix from camera metadata (for unmodified cameras or full-spectrum bodies with a UV/IR-cut hot-mirror filter)."*
  - **Raw Sensor (Full-Spectrum):** *"Bypasses the standard IR-cut color matrix so infrared, UV, and full-spectrum channels keep full separation without clipping."*
  - **WB Slider Range (if retained):** *"Standard (±0.6 EV) for normal light; Wide (±2.0 EV) for strong infrared/UV color casts."*
- **Expose silent no-ops explicitly:**
  - Pass `has_camera_matrix: camera_to_srgb != ColorMatrix::IDENTITY` and `negative_inverted: technical.negative.is_active()` into `show_normalization_step` (`code/src/ui/develop.rs:1650`).
  - When `negative_inverted` is true, disable the `Color Profile` chips with a 1-line weak label: *"Film Negative inversion active — sensor matrix bypassed."*
  - When `!has_camera_matrix` (e.g., Nikon Z 8), show a subtle badge on `Camera Default` (`"Camera Default (identity fallback)"`) so users aren't baffled when toggling does nothing.

#### 3. Clean Up the WB Control Model (Resets, Active Dot, Gain Bounds, & Effective Readout)
- **Fix the misleading `•` dot (`develop.rs:1723-1725`):** Track `Full-Spectrum & Profile •` only when `color_profile != CameraDefault || wb_range != Standard` (or when manual channel gains differ from a normal pipette pick), not simply because the user clicked the WB Pipette on a regular portrait.
- **Unify WB reset behavior (`develop.rs:1677-1689` vs `1776-1786`):** Remove the duplicate `As Shot` button inside the drawer (or make both perform the exact same clean reset: restore As Shot base + zero `Temperature`/`Tint`), and label the top WB header reset clearly as **`Reset WB`** (shown whenever `wb_custom_mul.is_some() || wb_temperature != 0.0 || wb_tint != 0.0`).
- **Align gain slider range with schema (`develop.rs:1886-1887`):** Use `WB_MUL_MIN..=WB_MUL_MAX` (`0.01..=64.0`) — or `0.02..=32.0` with clamping preserved when untouched — so deep 720nm/850nm/UV pipette samples aren't silently truncated.
- **Simplify the 3-gain UI (`develop.rs:1789-1802`):** Anchor `Green = 1.00` (read-only reference or hidden) and expose only **Red / Green Ratio** and **Blue / Green Ratio** (the true 2 degrees of freedom of white balance!), plus a 1-line weak readout of the **effective** multipliers *after* `Temperature`/`Tint` (`Effective: R 0.24 · G 1.00 · B 2.31`). Alternatively, if someone drags a raw gain slider, fold or zero `Temperature`/`Tint` (matching how the WB Pipette already resets `Temperature`/`Tint` to `0.0` in `app.rs:395-397`) so the sliders never lie about the active WB.

#### 4. Upgrade WB Pipette Ergonomics (`W` Shortcut + Clipped-Sample Guard + Luminance Feedback)
- **Add `W` keyboard shortcut** in Develop Step 2 (`code/src/ui/app.rs`) to toggle `wb_ui.wb_pipette_active` (matching Lightroom Classic, Capture One, and RawTherapee) and show `(W)` in the Pipette button tooltip (`develop.rs:1661`).
- **Clipped-pixel warning:** In `sample_white_balance_from_linear` (`code/src/pipeline/color.rs:163-220`), flag if any sampled linear channel is near saturation (`>= 0.98`) or near black (`<= 0.002`) and show a gentle footer warning (*"WB sample clipped in Red channel — click a midtone neutral area or foliage instead"*).
- **Mitigate the IR exposure-drop shock:** In `compute_white_balance_multipliers` (`color.rs:114`), normalizing by `max(R, G, B)` is great for highlight headroom, *or* `app.rs:395` can either preserve luminance on WB normalization (accepting HDR `> 1.0` linear values, which LowLab's entire `f32` tone/highlight pipeline already handles cleanly — `pipeline/tone.rs`, `pipeline/grade.rs`!) OR compute a clean luminance-matched base multiplier so clicking the WB Pipette on a 590nm/720nm shot neutralizes the cast **without plunging the preview 2 stops dark**. *(Note: Check highlight clipping carefully before changing headroom normalization; a luminance-preserving option or auto-compensating `wb_custom_mul` only up to soft highlight headroom is easy to unit-test in `pipeline/color.rs`.)*

---

### Tier 2 — High-Impact Workflow Redesigns (Directly Serves LowLab's Minimal-Effort Goal)

#### 5. Promote a Compact 1-Line `Color Profile` Selector Above White Balance (and Rename the Drawer)
Right now, `Color Profile` (a foundational Step 0 choice) and `Channel Multipliers` (an expert debugging tool) are bundled together under an intimidating `Full-Spectrum & Profile` drawer *below* Temperature/Tint.
- **Proposed Step 2 White Balance layout:**
  ```text
  Color Profile                                [ Camera ] [ Raw Sensor ]

  White Balance                                  [Reset WB] [Pipette (W)]
    Temperature   [========|========]  0
    Tint          [========|========]  0
    ▸ Advanced WB & Channel Gains
        WB Slider Range   [ Standard ] [ Wide ]    (only if not auto-progressive)
        Red / Green       [====|====]  1.00
        Blue / Green      [====|====]  1.00
        Effective: R 0.24 · G 1.00 · B 2.31
  ```
- **Why this works:**
  - Normal visible-light users see a clean, familiar 1-line `Profile` toggle (just like Lightroom Classic's Basic panel) and never need to open `Advanced WB & Channel Gains`.
  - Full-spectrum users immediately see `Raw Sensor` at the top of Step 2 — in the exact pipeline order (`Profile → WB → Exposure & Tone`).
  - Rename `Camera Default` / `Raw Sensor (Full-Spectrum)` to concise chips (`Camera` / `Raw Sensor` — or `Standard` / `Full-Spectrum`) with full explanatory tooltips so the chips fit cleanly on one row without wrapping (`develop.rs:1739-1750`).

#### 6. One-Click "Full-Spectrum Workflow" Quick-Start (Zero Guesswork for IR Shoots)
Compare Step 1's **`Film Negative`** section (`code/src/ui/develop.rs:804-905`): checking one box (`Invert film negative`) automatically runs `Auto-Analyze` (`res.analyze_negative = true`) and presents only the relevant tools (`Color (C-41) | B&W`, film base swatch + pipette + `Auto`).
Apply the exact same LowLab design pattern to full-spectrum shots:
- When a user switches `Color Profile` to **`Raw Sensor`** (or clicks a compact **`Full-Spectrum Setup`** button inside Step 2):
  1. Sets `color_profile = ColorProfile::RawSensorIdentity`.
  2. Automatically switches `wb_range = WbRange::Wide` (rescaling any existing Temp/Tint cleanly).
  3. Optionally activates the **WB Pipette** immediately with a context-aware viewport hint pill (`wb_overlay::show_with_hint`, already reusable at `code/src/ui/wb_overlay.rs:25`!):
     *"IR/Full-Spectrum WB · Click neutral gray/clouds (590nm, IR Chrome) or sunlit foliage (720nm) · Esc or Right-click to exit."*
- **Smart auto-hint on extreme WB pipette sample:** Even if the user didn't switch to `Raw Sensor` first, if the WB Pipette samples an extreme IR-like ratio (e.g., `mul[2] / mul[0] > 4.0` or `mul[0] / mul[2] > 4.0`) while `color_profile == ColorProfile::CameraDefault` and `has_camera_matrix` is true, display a small non-intrusive inline pill under White Balance:
  > *Strong IR/UV cast detected.* `[Switch to Raw Sensor]`
  One click fixes the hidden matrix-clipping trap without ever changing settings behind the user's back.

#### 7. Split Step 2 in Library `Paste Adjustments` (`White Balance & Profile` vs. `Exposure & Tone`)
- In `code/src/core/sidecar.rs` (`AdjustmentPasteMask`, around line 1895–1962) and `code/src/ui/library_dialogs.rs:125-137`, expand Step 2 just like Step 1 is already expanded:
  ```text
  Step 2 · Exposure & White Balance
    [x] White Balance & Color Profile   (wb_custom_mul, wb_temperature, wb_tint, wb_range, color_profile)
    [ ] Exposure, Tone & Presence       (exposure_ev, contrast, highlights, shadows, whites, blacks, texture, clarity, dehaze)
  ```
- **Why this is huge for full-spectrum users:** Photographers shoot 50–200 frames in a row with one screw-on filter (e.g., 590nm or 720nm) in changing sun/shade. They want to pick WB + `Raw Sensor` once on a gray-card or reference frame, hit `Copy Adjustments`, select the whole shoot in Library, and paste **only `White Balance & Color Profile`** without clobbering individual exposures.
- **Code cost:** Very small (~40 LOC across `sidecar.rs`, `library_dialogs.rs`, and unit tests); zero sidecar file schema change.

#### 8. Per-Camera Defaults (`"Set as default for [Camera Model]"`)
- Inspired directly by **Capture One** (*Base Characteristics → Save as Defaults for [Camera]*) and **Adobe Lightroom Classic** (*Raw Defaults → Override for specific cameras*), stored in `$XDG_CONFIG_HOME/lowlab/settings.sqlite3` (bump `DATABASE_SCHEMA_VERSION` from 8 → 9 with a tiny `camera_defaults (make TEXT, model TEXT, color_profile TEXT, wb_range TEXT, PRIMARY KEY (make, model))` table).
- **UX:** Right beside the `Color Profile` selector (or in a small `⋯` menu / link when a non-default profile is chosen), show:
  `Set as default for "Sony ILCE-6000"` (or `"Default for Sony ILCE-6000 ✓ [Clear]"`).
- **Behavior (strictly non-destructive & sidecar-canonical):** Applies **only** when opening an unedited RAW (no existing `.lowlab` sidecar, or default `NormalizationState`) from that exact `(make, model)` — and is also manageable in `Settings` (`code/src/ui/settings.rs`, aligning cleanly with **Phase 7.5 Settings Dialog Polish**, `ROADMAP.md:43`).
- **Why it fits LowLab:** A full-spectrum photographer with a dedicated converted body sets this *once*, and every future shoot from that body opens immediately in `Raw Sensor` + `Wide` WB with zero clicks. *(Note: if the user occasionally mounts a hot-mirror filter on the same body, switching back to `Camera` for that shot is still 1 click.)*

---

### Tier 3 — Deeper Enhancements (Evaluate Alongside Phase 7.1 & Post-v1.0)

#### 9. Seamless Phase 7.1 Bridge Between IR Presets (Step 3) and `Color Profile` (Step 2)
- Keep `DECISIONS.md`'s rule intact: **Presets strictly own Steps 3 & 5** (`ColorGradingState` + `EffectsState`), so applying a preset never silently clobbers Step 2 exposure or WB.
- Add an optional metadata hint on `PresetDefinition` (`recommended_profile: Option<ColorProfile>`, `code/src/core/presets.rs:48-56`) — set to `Some(ColorProfile::RawSensorIdentity)` on Phase 7.1's built-in IR presets (and optionally shown as an `"IR / Full-Spectrum"` category filter in `PresetFilter`, `code/src/ui/preset_dialog.rs:19-49`).
- When a user applies an IR preset while `normalization.color_profile == ColorProfile::CameraDefault` (and the camera has a non-identity matrix), show a 1-line inline banner right under the Step 3 Preset button:
  > *This IR preset works best with Raw Sensor profile.* `[Switch to Raw Sensor]`
- Also consider a subtle quick-link from Step 2 when `Raw Sensor` is active (*"Next: Step 3 › Channel Mixer / IR Presets"*) — or rely on the existing bottom `[ Next › ]` button (`develop.rs:460`) which already advances Step 2 → Step 3 cleanly!

#### 10. One-Click `Auto WB` (Camera-Linear Neutralizer)
- Alongside the WB Pipette in Step 2, an `Auto` button (running off the UI thread on `post_step1`, exactly like Step 1's `AnalyzeNegative` in `code/src/core/worker.rs:1098-1122`) using a simple grey-world / trimmed-midtone percentile neutralizer in camera-linear RGB.
- On a raw 590nm/720nm/850nm file that opens as a wall of deep red, 1-click `Auto` gets the image immediately into a workable false-color/neutral ballpark before fine-tuning with the Pipette or Temp/Tint — zero new crates, ~40 lines of pure Rust in `pipeline/color.rs`.

#### 11. Custom 3×3 Camera Matrix / Profile Import (Post-v1.0 Candidate)
- `project/PROJECT.md:24` and `project/DECISIONS.md:235-247` already designed `ColorMatrix([[f32; 3]; 3])` as swappable.
- Post-v1.0, LowLab could support lightweight user-supplied 3×3 matrices (e.g., TOML files in `$XDG_CONFIG_HOME/lowlab/profiles/` or reading the `ColorMatrix1/2` tags from an existing `.dcp` file) for users who calibrate a converted body with a hot-mirror filter or Kolari/LifePixel color chart. This is *not* needed to make `Full-Spectrum & Profile` easy to use today, and should stay deferred until validated by real user demand.

---

### What to **Avoid** (Anti-Patterns for LowLab)
- **Do NOT split WB across two modules** like darktable (`white balance` camera reference + `color calibration` CAT). It is mathematically elegant for color scientists but high-friction for LowLab's *"minimal user effort"* audience.
- **Do NOT build a DNG/ICC profile editor** or expose 9 raw `3×3` matrix numbers in the Step 2 sidebar.
- **Do NOT let Step 3 Presets silently mutate Step 2 (`NormalizationState`).** That breaks LowLab's cleanest architectural guarantee (`DECISIONS.md:575-577`): swapping creative looks never disturbs per-photo Exposure or WB.
- **Do NOT add camera-body auto-guessing heuristics that silently flip `ColorProfile` on normal cameras.** Explicit opt-in (*"Set as default for [Camera Model]"*) or an explicit 1-click suggestion pill is predictable and trustworthy.

---

## 6. Recommended Implementation Sequence & Code Touchpoints

This slots directly into LowLab's existing Phase 7 plan (`project/ROADMAP.md:38-44`) without scope creep or new dependencies:

| Priority | Change | Code Touchpoints | Schema / DB Impact | Fits Phase |
|---|---|---|---|---|
| **P0 (Quick Win)** | Fix `Standard ↔ Wide` rescaling (no jump); add tooltips; hide/annotate silent no-ops (`has_camera_matrix`, `negative_inverted`); fix `fs_active` dot; unify `Reset WB`; align gain range `0.01..=64.0` & simplify to R/G + B/G + effective readout | `code/src/ui/develop.rs` (`show_normalization_step`, `wb_gain_slider`), `code/src/pipeline/color.rs` | None (`sidecar v1` unchanged) | Phase 7.1 prep |
| **P0 (Quick Win)** | Add `W` shortcut for WB Pipette, clipped-channel warning toast, and context-aware IR pipette hint | `code/src/ui/app.rs`, `code/src/ui/wb_overlay.rs`, `code/src/pipeline/color.rs` | None | Phase 7.1 prep |
| **P1 (High Impact)** | Promote compact 1-line `Color Profile` selector above White Balance; rename drawer to `Advanced WB & Channel Gains`; add 1-click IR cast suggestion pill when pipette detects extreme ratio | `code/src/ui/develop.rs`, `code/src/ui/app.rs` | None | Phase 7.1 |
| **P1 (High Impact)** | Split Step 2 in `Paste Adjustments` into `White Balance & Color Profile` + `Exposure, Tone & Presence` | `code/src/core/sidecar.rs` (`AdjustmentPasteMask`), `code/src/ui/library_dialogs.rs` | None (ephemeral paste mask) | Phase 7.1 |
| **P1 (High Impact)** | Add `recommended_profile` hint on Phase 7.1 IR built-in presets + 1-click `[Switch to Raw Sensor]` banner in Step 3 | `code/src/core/presets.rs`, `code/src/ui/preset_dialog.rs`, `code/src/ui/develop.rs` | None (`PresetFile` optional field) | Phase 7.1 |
| **P2 (Workflow Polish)** | Per-camera `Color Profile` & `WbRange` defaults (`"Set as default for [Camera Model]"`) + management section in Settings | `code/src/core/settings.rs` (`v9` `camera_defaults`), `code/src/ui/develop.rs`, `code/src/ui/settings.rs`, `code/src/ui/app.rs` | `settings.sqlite3` v8 → v9 | Phase 7.5 |
| **P2 (Optional)** | One-click `Auto WB` (off-UI-thread camera-linear neutralizer) | `code/src/pipeline/color.rs`, `code/src/core/worker.rs`, `code/src/core/app_state.rs`, `code/src/ui/develop.rs` | None | Phase 7.1 / Later |

---

## 7. Sources

### Repository Primary Sources
- `project/PROJECT.md` (lines 17–35): Target full-spectrum camera users, full-spectrum design considerations, core goals.
- `project/DECISIONS.md` (lines 226–247, 274–285, 513–534, 560–596, 636–668): Channel-level WB & swappable color matrix constraint; Phase 0 Nikon Z 8 missing-matrix finding; relative Temp/Tint over channel multipliers; 5-step workflow & strict Step 3/5 preset ownership; Phase 3 WB pipette, Full-Spectrum & Profile, and Step 3 Channel Mixer decisions.
- `project/ROADMAP.md` (lines 24, 38–44): Phase 3 Full-Spectrum completion; upcoming Phase 7.1 (Full-Spectrum / IR Built-in Presets) and Phase 7.5 (Settings Dialog Polish).
- `code/AGENTS.md` (lines 15–35, 169–191): Project philosophy (*simplicity over feature completeness*, *clarity over configurability*), explicit color-space handling rules.
- `code/src/ui/develop.rs` (lines 116–118, 254–264, 804–905, 1650–1915, 2022–2145): Step 1 `Film Negative` UX pattern, Step 2 `show_normalization_step` (`Full-Spectrum & Profile` collapsible drawer, `fs_active`, `Color Profile`, `WB Slider Range`, `As Shot` vs `Custom ×`, `wb_gain_slider` `0.05..=16.0`), and Step 3 `show_channel_mixer_section` (`R ↔ B Swap`).
- `code/src/pipeline/color.rs` (lines 25–155, 163–275, 435–465): `ColorMatrix::from_libraw_rgb_cam` identity fallback, `normalize_white_balance_multipliers` headroom scaling, `green_normalized_multipliers`, `compute_white_balance_multipliers` (`Standard` `±0.6/±0.25` vs `Wide` `±2.0/±1.0` stops), `sample_white_balance_from_linear`, and `apply_color_matrix` `.max(0.0)` out-of-gamut clamp.
- `code/src/pipeline/preview.rs` (lines 451–497): `apply_normalization_stage` execution order and silent `negative_inverted` override of `camera_wb` and `color_profile`.
- `code/src/core/sidecar.rs` (lines 44–45, 578–668, 679–733, 1937–1962): `WB_MUL_MIN`/`WB_MUL_MAX` (`0.01..=64.0`), `ColorProfile`, `WbRange`, `NormalizationState`, `ChannelMixerState::rb_swap()`, and coarse `AdjustmentPasteMask::normalization` in `apply_paste`.
- `code/src/core/presets.rs` (lines 1–65): Preset Step 3 & Step 5 ownership and `PresetDefinition` structure.
- `code/src/core/loader.rs` (lines 44–78, 412–426): `RawMetadata` (`camera_wb`, `camera_to_srgb`) and LibRaw camera-linear decode parameters.
- `code/src/ui/wb_overlay.rs` (lines 1–151): Interactive 5×5 WB Pipette viewport reticle and reusable `show_with_hint` helper.
- `code/src/ui/app.rs` (lines 385–413, 4259–4360): WB pipette sample application (`wb_custom_mul`, zeroing `wb_temperature`/`wb_tint`, footer readout) and viewport overlay routing.
- `code/src/ui/library_dialogs.rs` (lines 103–165): Library `Paste Adjustments` modal showing Step 1's 4 granular checkboxes vs Step 2's single `normalization` checkbox.
- `code/src/ui/settings.rs` (lines 1–232): Current Settings dialog layout (Lensfun XML + Library Index).

### External Official Primary Documentation
- **darktable Official User Manual:**
  - *Color Calibration module (CAT bypass, `none (bypass)`, `same as pipeline (D50)`, integrated RGB channel mixer):* https://docs.darktable.org/usermanual/en/module-reference/processing-modules/color-calibration/
  - *White Balance module (`camera reference` D65 & raw channel multipliers):* https://docs.darktable.org/usermanual/en/module-reference/processing-modules/white-balance/
  - *Module Presets (auto-apply presets to matching camera EXIF):* https://docs.darktable.org/usermanual/en/darkroom/processing-modules/presets/
- **RawTherapee Official Documentation (RawPedia):**
  - *White Balance (extended temperature range, Spot WB `W`, Auto WB):* https://rawpedia.rawtherapee.com/White_Balance
  - *Color Management (`No profile`, `Camera standard`, auto-matched & custom DCP/ICC profiles):* https://rawpedia.rawtherapee.com/Color_Management
  - *Channel Mixer (RGB channel remapping / IR false-color swap):* https://rawpedia.rawtherapee.com/Channel_Mixer
- **Adobe Lightroom Classic / Camera Raw Official Help:**
  - *Raw Defaults (`Override global setting for specific cameras` by model/serial):* https://helpx.adobe.com/lightroom-classic/help/raw-defaults.html
  - *Basic color and tone / Profile Browser & White Balance eyedropper:* https://helpx.adobe.com/lightroom-classic/help/color-tone-basics.html
  - *Adjust color rendering & Camera Calibration / DNG profiles:* https://helpx.adobe.com/camera-raw/using/adjust-color-rendering-camera-calibration.html
- **Capture One Official Support:**
  - *Base Characteristics (ICC Profile, Curve, and "Save as Defaults for [Camera]"):* https://support.captureone.com/hc/en-us/articles/360002546597-Base-Characteristics
  - *White Balance tool & Eyedropper (`W`):* https://support.captureone.com/hc/en-us/articles/360002546637-White-Balance
- **Primary Infrared / Full-Spectrum Conversion Workflow Guides:**
  - *Kolari Vision — Infrared Custom White Balance & Post-Processing Workflows (590nm, 720nm, 850nm, IR Chrome, DNG Profiles):* https://kolarivision.com/infrared-custom-white-balance/ and https://kolarivision.com/post-infrared-photo-editing/
  - *LifePixel — Infrared Photography Post-Processing & Channel Swap Tutorials:* https://www.lifepixel.com/tutorials/infrared-photoshop-basics
