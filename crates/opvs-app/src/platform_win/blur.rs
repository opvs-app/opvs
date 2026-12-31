#![cfg(windows)]

use std::sync::Mutex;

use anyhow::Result;
use tracing::warn;
use windows::core::{implement, Interface, GUID, HSTRING, PCWSTR};
use windows::Foundation::{IPropertyValue, PropertyValue};
use windows::Graphics::Effects::{
    IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectSource_Impl, IGraphicsEffect_Impl,
};
use windows::Win32::Foundation::E_INVALIDARG;
use windows::Win32::Graphics::Direct2D::{
    CLSID_D2D1GaussianBlur, CLSID_D2D1Saturation, D2D1_GAUSSIANBLUR_OPTIMIZATION_BALANCED,
};
use windows::Win32::System::WinRT::Graphics::Direct2D::{
    IGraphicsEffectD2D1Interop, IGraphicsEffectD2D1Interop_Impl, GRAPHICS_EFFECT_PROPERTY_MAPPING,
    GRAPHICS_EFFECT_PROPERTY_MAPPING_DIRECT,
};
use windows::UI::Color;
use windows::UI::Composition::{
    CompositionBrush, CompositionClip, CompositionEffectSourceParameter, CompositionGeometry,
    CompositionRoundedRectangleGeometry, CompositionShadow, Compositor, ContainerVisual,
    DropShadow, SpriteVisual,
};
use windows_numerics::{Vector2, Vector3};

const DEFAULT_BLUR_SIGMA: f32 = 26.0;
const GLASS_SATURATION: f32 = 1.45;
const SHADOW_BLUR_RADIUS: f32 = 28.0;
const SHADOW_OFFSET_Y: f32 = 8.0;
const POS_EPS: f32 = 0.25;
const OPACITY_EPS: f32 = 0.005;

/// Физический прямоугольник стеклянной области в клиентских координатах окна (пиксели).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlurRegion {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub corner_radius: f32,
    pub opacity: f32,
    pub cast_shadow: bool,
    pub is_light: bool,
}

fn sanitize_region(r: BlurRegion) -> Option<BlurRegion> {
    if !r.x.is_finite()
        || !r.y.is_finite()
        || !r.width.is_finite()
        || !r.height.is_finite()
        || !r.corner_radius.is_finite()
        || !r.opacity.is_finite()
    {
        return None;
    }
    if r.width < 1.0 || r.height < 1.0 || r.opacity <= 0.01 {
        return None;
    }
    let max_radius = (r.width.min(r.height) * 0.5).max(0.0);
    Some(BlurRegion {
        x: r.x.round(),
        y: r.y.round(),
        width: r.width.round(),
        height: r.height.round(),
        corner_radius: r.corner_radius.clamp(0.0, max_radius),
        opacity: r.opacity.clamp(0.0, 1.0),
        cast_shadow: r.cast_shadow,
        is_light: r.is_light,
    })
}

fn region_changed(prev: Option<BlurRegion>, next: BlurRegion) -> bool {
    let Some(p) = prev else {
        return true;
    };
    (p.x - next.x).abs() >= POS_EPS
        || (p.y - next.y).abs() >= POS_EPS
        || (p.width - next.width).abs() >= POS_EPS
        || (p.height - next.height).abs() >= POS_EPS
        || (p.corner_radius - next.corner_radius).abs() >= POS_EPS
        || (p.opacity - next.opacity).abs() >= OPACITY_EPS
        || p.cast_shadow != next.cast_shadow
        || p.is_light != next.is_light
}

fn shadow_color_for_theme(is_light: bool) -> Color {
    if is_light {
        Color {
            A: 56,
            R: 15,
            G: 23,
            B: 42,
        }
    } else {
        Color {
            A: 148,
            R: 0,
            G: 0,
            B: 0,
        }
    }
}

/// Собственная реализация D2D1 Gaussian Blur эффекта без внешней Win2D DLL.
#[implement(IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectD2D1Interop)]
struct GaussianBlurEffect {
    name: Mutex<HSTRING>,
    blur_amount: f32,
    source: IGraphicsEffectSource,
}

impl GaussianBlurEffect {
    fn new(blur_amount: f32, source: IGraphicsEffectSource) -> Self {
        Self {
            name: Mutex::new(HSTRING::from("OpvsGaussianBlur")),
            blur_amount,
            source,
        }
    }
}

impl IGraphicsEffectSource_Impl for GaussianBlurEffect_Impl {}

impl IGraphicsEffect_Impl for GaussianBlurEffect_Impl {
    fn Name(&self) -> windows::core::Result<HSTRING> {
        Ok(self.name.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    fn SetName(&self, name: &HSTRING) -> windows::core::Result<()> {
        *self.name.lock().unwrap_or_else(|e| e.into_inner()) = name.clone();
        Ok(())
    }
}

impl IGraphicsEffectD2D1Interop_Impl for GaussianBlurEffect_Impl {
    fn GetEffectId(&self) -> windows::core::Result<GUID> {
        Ok(CLSID_D2D1GaussianBlur)
    }

    fn GetNamedPropertyMapping(
        &self,
        name: &PCWSTR,
        index: *mut u32,
        mapping: *mut GRAPHICS_EFFECT_PROPERTY_MAPPING,
    ) -> windows::core::Result<()> {
        let prop_name = unsafe { name.to_string().unwrap_or_default() };
        if prop_name == "BlurAmount" {
            unsafe {
                if !index.is_null() {
                    *index = 0;
                }
                if !mapping.is_null() {
                    *mapping = GRAPHICS_EFFECT_PROPERTY_MAPPING_DIRECT;
                }
            }
            Ok(())
        } else {
            Err(E_INVALIDARG.into())
        }
    }

    fn GetPropertyCount(&self) -> windows::core::Result<u32> {
        Ok(3)
    }

    fn GetProperty(&self, index: u32) -> windows::core::Result<IPropertyValue> {
        let val = match index {
            // D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION
            0 => PropertyValue::CreateSingle(self.blur_amount)?,
            // D2D1_GAUSSIANBLUR_PROP_OPTIMIZATION
            1 => PropertyValue::CreateUInt32(D2D1_GAUSSIANBLUR_OPTIMIZATION_BALANCED.0 as u32)?,
            // D2D1_GAUSSIANBLUR_PROP_BORDER_MODE (D2D1_BORDER_MODE_HARD = 1)
            2 => PropertyValue::CreateUInt32(1)?,
            _ => return Err(E_INVALIDARG.into()),
        };
        val.cast()
    }

    fn GetSource(&self, index: u32) -> windows::core::Result<IGraphicsEffectSource> {
        if index == 0 {
            Ok(self.source.clone())
        } else {
            Err(E_INVALIDARG.into())
        }
    }

    fn GetSourceCount(&self) -> windows::core::Result<u32> {
        Ok(1)
    }
}

/// Собственная реализация D2D1 Saturation эффекта для сочного живого стекла без серой мути.
#[implement(IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectD2D1Interop)]
struct SaturationEffect {
    name: Mutex<HSTRING>,
    saturation: f32,
    source: IGraphicsEffectSource,
}

impl SaturationEffect {
    fn new(saturation: f32, source: IGraphicsEffectSource) -> Self {
        Self {
            name: Mutex::new(HSTRING::from("OpvsGlassSaturation")),
            saturation,
            source,
        }
    }
}

impl IGraphicsEffectSource_Impl for SaturationEffect_Impl {}

impl IGraphicsEffect_Impl for SaturationEffect_Impl {
    fn Name(&self) -> windows::core::Result<HSTRING> {
        Ok(self.name.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    fn SetName(&self, name: &HSTRING) -> windows::core::Result<()> {
        *self.name.lock().unwrap_or_else(|e| e.into_inner()) = name.clone();
        Ok(())
    }
}

impl IGraphicsEffectD2D1Interop_Impl for SaturationEffect_Impl {
    fn GetEffectId(&self) -> windows::core::Result<GUID> {
        Ok(CLSID_D2D1Saturation)
    }

    fn GetNamedPropertyMapping(
        &self,
        name: &PCWSTR,
        index: *mut u32,
        mapping: *mut GRAPHICS_EFFECT_PROPERTY_MAPPING,
    ) -> windows::core::Result<()> {
        let prop_name = unsafe { name.to_string().unwrap_or_default() };
        if prop_name == "Saturation" {
            unsafe {
                if !index.is_null() {
                    *index = 0;
                }
                if !mapping.is_null() {
                    *mapping = GRAPHICS_EFFECT_PROPERTY_MAPPING_DIRECT;
                }
            }
            Ok(())
        } else {
            Err(E_INVALIDARG.into())
        }
    }

    fn GetPropertyCount(&self) -> windows::core::Result<u32> {
        Ok(1)
    }

    fn GetProperty(&self, index: u32) -> windows::core::Result<IPropertyValue> {
        match index {
            // D2D1_SATURATION_PROP_SATURATION
            0 => PropertyValue::CreateSingle(self.saturation)?.cast(),
            _ => Err(E_INVALIDARG.into()),
        }
    }

    fn GetSource(&self, index: u32) -> windows::core::Result<IGraphicsEffectSource> {
        if index == 0 {
            Ok(self.source.clone())
        } else {
            Err(E_INVALIDARG.into())
        }
    }

    fn GetSourceCount(&self) -> windows::core::Result<u32> {
        Ok(1)
    }
}

fn create_effect_brush(
    compositor: &Compositor,
    effect: &IGraphicsEffect,
    use_host_backdrop: bool,
) -> Result<CompositionBrush> {
    let factory = compositor.CreateEffectFactory(effect)?;
    let effect_brush = factory.CreateBrush()?;
    let backdrop: CompositionBrush = if use_host_backdrop {
        compositor.CreateHostBackdropBrush()?.cast()?
    } else {
        compositor.CreateBackdropBrush()?.cast()?
    };
    effect_brush.SetSourceParameter(&HSTRING::from("backdrop"), &backdrop)?;
    Ok(effect_brush.cast()?)
}

pub(crate) fn build_blur_brush(
    compositor: &Compositor,
    use_host_backdrop: bool,
    sigma: f32,
) -> Result<CompositionBrush> {
    let source_param = CompositionEffectSourceParameter::Create(&HSTRING::from("backdrop"))?;
    let source_iface: IGraphicsEffectSource = source_param.cast()?;
    let blur_source: IGraphicsEffectSource =
        GaussianBlurEffect::new(sigma, source_iface.clone()).into();
    let sat_effect: IGraphicsEffect = SaturationEffect::new(GLASS_SATURATION, blur_source).into();

    match create_effect_brush(compositor, &sat_effect, use_host_backdrop) {
        Ok(brush) => Ok(brush),
        Err(err) => {
            warn!("platform_win: D2D1 Blur+Saturation chain failed ({err}), falling back to GaussianBlur");
            let blur_only: IGraphicsEffect = GaussianBlurEffect::new(sigma, source_iface).into();
            create_effect_brush(compositor, &blur_only, use_host_backdrop)
        }
    }
}

struct BlurSlot {
    container: ContainerVisual,
    shadow_visual: SpriteVisual,
    drop_shadow: Option<DropShadow>,
    blur_visual: SpriteVisual,
    rounded_geom: Option<CompositionRoundedRectangleGeometry>,
    rounded_clip: Option<CompositionClip>,
    clip_attached: bool,
    shadow_visible: bool,
    visible: bool,
    last: Option<BlurRegion>,
}

impl BlurSlot {
    fn new(compositor: &Compositor, brush: &CompositionBrush) -> Result<Self> {
        let container = compositor.CreateContainerVisual()?;
        container.SetRelativeSizeAdjustment(Vector2 { X: 1.0, Y: 1.0 })?;
        let children = container.Children()?;

        let shadow_visual = compositor.CreateSpriteVisual()?;
        shadow_visual.SetIsVisible(false)?;
        let drop_shadow = match compositor.CreateDropShadow() {
            Ok(shadow) => {
                let _ = shadow.SetBlurRadius(SHADOW_BLUR_RADIUS);
                let _ = shadow.SetOffset(Vector3 {
                    X: 0.0,
                    Y: SHADOW_OFFSET_Y,
                    Z: 0.0,
                });
                let _ = shadow.SetColor(shadow_color_for_theme(false));
                if let Ok(base) = shadow.cast::<CompositionShadow>() {
                    if shadow_visual.SetShadow(&base).is_ok() {
                        Some(shadow)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            Err(_) => None,
        };
        children.InsertAtTop(&shadow_visual)?;

        let blur_visual = compositor.CreateSpriteVisual()?;
        blur_visual.SetBrush(brush)?;
        blur_visual.SetIsVisible(false)?;
        children.InsertAtTop(&blur_visual)?;

        let (rounded_geom, rounded_clip) = match compositor.CreateRoundedRectangleGeometry() {
            Ok(geom) => match geom
                .cast::<CompositionGeometry>()
                .and_then(|base| compositor.CreateGeometricClipWithGeometry(&base))
                .and_then(|gclip| gclip.cast::<CompositionClip>())
            {
                Ok(clip) => (Some(geom), Some(clip)),
                Err(_) => (None, None),
            },
            Err(_) => (None, None),
        };

        Ok(Self {
            container,
            shadow_visual,
            drop_shadow,
            blur_visual,
            rounded_geom,
            rounded_clip,
            clip_attached: false,
            shadow_visible: false,
            visible: false,
            last: None,
        })
    }

    fn apply(&mut self, region: BlurRegion) {
        if !region_changed(self.last, region) && self.visible {
            return;
        }
        let _ = self.blur_visual.SetOffset(Vector3 {
            X: region.x,
            Y: region.y,
            Z: 0.0,
        });
        let _ = self.blur_visual.SetSize(Vector2 {
            X: region.width,
            Y: region.height,
        });
        let _ = self.blur_visual.SetOpacity(region.opacity);

        if region.corner_radius > 0.5 {
            if let (Some(geom), Some(clip)) =
                (self.rounded_geom.as_ref(), self.rounded_clip.as_ref())
            {
                let _ = geom.SetSize(Vector2 {
                    X: region.width,
                    Y: region.height,
                });
                let _ = geom.SetCornerRadius(Vector2 {
                    X: region.corner_radius,
                    Y: region.corner_radius,
                });
                if !self.clip_attached {
                    let _ = self.blur_visual.SetClip(clip);
                    self.clip_attached = true;
                }
            }
        } else if self.clip_attached {
            let _ = self.blur_visual.SetClip(None::<&CompositionClip>);
            self.clip_attached = false;
        }

        if region.cast_shadow {
            if let Some(shadow) = self.drop_shadow.as_ref() {
                let inset = (region.corner_radius * 0.25).clamp(0.0, 4.0);
                let _ = self.shadow_visual.SetOffset(Vector3 {
                    X: region.x + inset,
                    Y: region.y + inset,
                    Z: 0.0,
                });
                let _ = self.shadow_visual.SetSize(Vector2 {
                    X: (region.width - inset * 2.0).max(1.0),
                    Y: (region.height - inset * 2.0).max(1.0),
                });
                let _ = shadow.SetColor(shadow_color_for_theme(region.is_light));
                let _ = shadow.SetOpacity(region.opacity);
                if !self.shadow_visible {
                    let _ = self.shadow_visual.SetIsVisible(true);
                    self.shadow_visible = true;
                }
            }
        } else if self.shadow_visible {
            let _ = self.shadow_visual.SetIsVisible(false);
            self.shadow_visible = false;
        }

        if !self.visible {
            let _ = self.blur_visual.SetIsVisible(true);
            self.visible = true;
        }
        self.last = Some(region);
    }

    fn hide(&mut self) {
        if self.visible {
            let _ = self.blur_visual.SetIsVisible(false);
            self.visible = false;
        }
        if self.shadow_visible {
            let _ = self.shadow_visual.SetIsVisible(false);
            self.shadow_visible = false;
        }
        self.last = None;
    }
}

/// Пул аппаратных D2D1-блюр слотов и нативных теней (Слой 3: над mpv и WebView2, под Slint UI).
pub(crate) struct BlurLayer {
    compositor: Compositor,
    container: ContainerVisual,
    brush: Option<CompositionBrush>,
    slots: Vec<BlurSlot>,
}

impl BlurLayer {
    pub(crate) fn new(compositor: &Compositor) -> Result<Self> {
        let container = compositor.CreateContainerVisual()?;
        container.SetRelativeSizeAdjustment(Vector2 { X: 1.0, Y: 1.0 })?;

        let brush = match build_blur_brush(compositor, false, DEFAULT_BLUR_SIGMA) {
            Ok(b) => Some(b),
            Err(err) => {
                warn!("platform_win: D2D1 BackdropBlur unavailable, falling back to Slint glass tint: {err}");
                None
            }
        };

        Ok(Self {
            compositor: compositor.clone(),
            container,
            brush,
            slots: Vec::with_capacity(6),
        })
    }

    pub(crate) fn visual(&self) -> &ContainerVisual {
        &self.container
    }

    pub(crate) fn sync_regions(&mut self, raw_regions: &[BlurRegion]) {
        let Some(brush) = self.brush.clone() else {
            return;
        };

        let mut active_idx = 0usize;
        for &raw in raw_regions {
            let Some(clean) = sanitize_region(raw) else {
                continue;
            };
            if active_idx >= self.slots.len() {
                match BlurSlot::new(&self.compositor, &brush) {
                    Ok(slot) => {
                        if let Ok(children) = self.container.Children() {
                            let _ = children.InsertAtTop(&slot.container);
                        }
                        self.slots.push(slot);
                    }
                    Err(err) => {
                        warn!("platform_win: failed to create BlurSlot: {err}");
                        break;
                    }
                }
            }
            self.slots[active_idx].apply(clean);
            active_idx += 1;
        }

        for slot in &mut self.slots[active_idx..] {
            slot.hide();
        }
    }

    pub(crate) fn hide_all(&mut self) {
        for slot in &mut self.slots {
            slot.hide();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{region_changed, sanitize_region, BlurRegion};

    #[test]
    fn sanitize_region_filters_empty_and_clamps_radius() {
        let empty = BlurRegion {
            x: 10.0,
            y: 10.0,
            width: 0.0,
            height: 200.0,
            corner_radius: 12.0,
            opacity: 1.0,
            cast_shadow: true,
            is_light: false,
        };
        assert!(sanitize_region(empty).is_none());

        let invisible = BlurRegion {
            x: 0.0,
            y: 0.0,
            width: 300.0,
            height: 200.0,
            corner_radius: 12.0,
            opacity: 0.005,
            cast_shadow: true,
            is_light: false,
        };
        assert!(sanitize_region(invisible).is_none());

        let big_r = BlurRegion {
            x: 10.4,
            y: 20.6,
            width: 100.2,
            height: 40.0,
            corner_radius: 99.0,
            opacity: 1.5,
            cast_shadow: true,
            is_light: true,
        };
        let clean = sanitize_region(big_r).expect("valid region");
        assert_eq!(clean.x, 10.0);
        assert_eq!(clean.y, 21.0);
        assert_eq!(clean.width, 100.0);
        assert_eq!(clean.height, 40.0);
        assert_eq!(clean.corner_radius, 20.0);
        assert_eq!(clean.opacity, 1.0);
        assert!(clean.cast_shadow && clean.is_light);
    }

    #[test]
    fn region_changed_respects_epsilon() {
        let base = BlurRegion {
            x: 100.0,
            y: 50.0,
            width: 340.0,
            height: 600.0,
            corner_radius: 12.0,
            opacity: 1.0,
            cast_shadow: true,
            is_light: false,
        };
        assert!(region_changed(None, base));
        assert!(!region_changed(Some(base), base));
        let tiny = BlurRegion {
            x: 100.1,
            opacity: 0.998,
            ..base
        };
        assert!(!region_changed(Some(base), tiny));
        let moved = BlurRegion { x: 101.0, ..base };
        assert!(region_changed(Some(base), moved));
        let flipped_theme = BlurRegion {
            is_light: true,
            ..base
        };
        assert!(region_changed(Some(base), flipped_theme));
    }
}
