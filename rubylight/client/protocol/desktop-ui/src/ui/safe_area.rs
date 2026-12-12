//! Mobile safe-area insets, form-factor classification, and soft-keyboard inset tracking for
//! responsive iOS/iPadOS and narrow-window UI layout.

use egui::{Context, Id, Rect, pos2};
use nightjar_policy::viewport_scale::FormFactor;

/// Logical-point safe-area insets (notch, Dynamic Island, status bar, home indicator).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SafeAreaInsets {
    pub top: f32,
    pub bottom: f32,
    pub left: f32,
    pub right: f32,
}

impl SafeAreaInsets {
    pub const ZERO: Self = Self {
        top: 0.0,
        bottom: 0.0,
        left: 0.0,
        right: 0.0,
    };

    /// Shrinks `rect` by the safe-area insets, clamping width and height to at least 1 pt.
    pub fn inset_rect(self, rect: Rect) -> Rect {
        let min_x = (rect.left() + self.left).min(rect.right() - 1.0);
        let max_x = (rect.right() - self.right).max(min_x + 1.0);
        let min_y = (rect.top() + self.top).min(rect.bottom() - 1.0);
        let max_y = (rect.bottom() - self.bottom).max(min_y + 1.0);
        Rect::from_min_max(pos2(min_x, min_y), pos2(max_x, max_y))
    }
}

/// Platform viewport metadata stored in `egui::Context` each frame so every overlay and launcher
/// surface respects notches, keyboard occlusion, touch targets, and phone/tablet layouts without
/// breaking desktop tests or golden signatures.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MobileContext {
    pub safe: SafeAreaInsets,
    pub keyboard_bottom: f32,
    pub form: FormFactor,
    pub touch_device: bool,
}

impl Default for MobileContext {
    fn default() -> Self {
        Self {
            safe: SafeAreaInsets::ZERO,
            keyboard_bottom: 0.0,
            form: FormFactor::Desktop,
            touch_device: false,
        }
    }
}

fn mobile_context_id() -> Id {
    Id::unique("nightjar-mobile-context")
}

/// Stores `ctx_meta` in `ctx`'s temporary per-frame data.
pub fn set_mobile_context(ctx: &Context, meta: MobileContext) {
    ctx.data_mut(|d| d.insert_temp(mobile_context_id(), meta));
}

/// Reads the current [`MobileContext`] from `ctx` (defaults to Desktop with zero insets).
pub fn mobile_context(ctx: &Context) -> MobileContext {
    ctx.data(|d| d.get_temp::<MobileContext>(mobile_context_id()))
        .unwrap_or_default()
}

/// Current safe-area insets in egui logical points.
pub fn safe_area(ctx: &Context) -> SafeAreaInsets {
    mobile_context(ctx).safe
}

/// Current viewport [`FormFactor`] (`Phone`, `Tablet`, or `Desktop`).
pub fn form_factor(ctx: &Context) -> FormFactor {
    mobile_context(ctx).form
}

/// Whether the host device is a touch-first mobile device (iOS/iPadOS).
pub fn is_touch_device(ctx: &Context) -> bool {
    mobile_context(ctx).touch_device
}

/// Current on-screen soft keyboard height in egui logical points (0 when hidden).
pub fn keyboard_inset_bottom(ctx: &Context) -> f32 {
    mobile_context(ctx).keyboard_bottom.max(0.0)
}

/// Classifies a logical viewport size into [`FormFactor`] when running on iOS/iPadOS (`is_ios`).
/// iPhones map to [`FormFactor::Phone`] (portrait bottom-sheet Control Center), while iPads and
/// desktops map to [`FormFactor::Desktop`] (right-edge dock).
pub fn classify_form_factor(is_ios: bool, is_pad: bool, width_pt: f32, height_pt: f32) -> FormFactor {
    if !is_ios {
        return FormFactor::Desktop;
    }
    let short_edge = width_pt.min(height_pt);
    if is_pad || short_edge >= 600.0 {
        FormFactor::Desktop
    } else {
        FormFactor::Phone
    }
}

/// True when the launcher should move primary destinations into a compact phone bottom tab bar.
pub fn uses_bottom_tab_bar(ctx: &Context, screen: Rect) -> bool {
    is_touch_device(ctx) && screen.width() < 600.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::vec2;

    #[test]
    fn inset_rect_respects_safe_area_and_never_inverts() {
        let full = Rect::from_min_size(pos2(0.0, 0.0), vec2(393.0, 852.0));
        let safe = SafeAreaInsets {
            top: 59.0,
            bottom: 34.0,
            left: 0.0,
            right: 0.0,
        };
        let usable = safe.inset_rect(full);
        assert_eq!(usable.top(), 59.0);
        assert_eq!(usable.bottom(), 818.0);
        assert_eq!(usable.width(), 393.0);

        let tiny = Rect::from_min_size(pos2(0.0, 0.0), vec2(10.0, 10.0));
        let clamped = safe.inset_rect(tiny);
        assert!(clamped.width() >= 1.0 && clamped.height() >= 1.0);
    }

    #[test]
    fn classify_form_factor_separates_desktop_iphone_and_ipad() {
        assert_eq!(classify_form_factor(false, false, 390.0, 844.0), FormFactor::Desktop);
        assert_eq!(classify_form_factor(true, false, 393.0, 852.0), FormFactor::Phone);
        assert_eq!(classify_form_factor(true, false, 852.0, 393.0), FormFactor::Phone);
        assert_eq!(classify_form_factor(true, true, 1024.0, 768.0), FormFactor::Desktop);
        assert_eq!(classify_form_factor(true, false, 744.0, 1133.0), FormFactor::Desktop);
    }
}
