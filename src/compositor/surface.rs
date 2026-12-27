//! Window surface naming and resize preparation for the compositor.

use super::*;

/// Rectangles of the CRTCs that currently drive a display.
pub(crate) fn active_crtc_boxes(
    conn: &RustConnection,
    root: Window,
) -> Option<Vec<(i16, i16, u16, u16)>> {
    let resources = conn
        .randr_get_screen_resources_current(root)
        .ok()?
        .reply()
        .ok()?;
    let mut boxes = Vec::new();
    for &crtc in &resources.crtcs {
        let Some(info) = conn
            .randr_get_crtc_info(crtc, resources.config_timestamp)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        else {
            continue;
        };
        if info.mode != 0 && info.width > 0 && info.height > 0 {
            boxes.push((info.x, info.y, info.width, info.height));
        }
    }
    Some(boxes)
}

/// Read an opt-in diagnostic switch. Only explicit truthy values enable it.
pub(crate) fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

pub(crate) fn make_entry(
    conn: &RustConnection,
    window: Window,
    visual_formats: &HashMap<Visualid, Pictformat>,
    format_depths: &HashMap<Pictformat, u8>,
    fallback_format: Pictformat,
) -> Option<WindowEntry> {
    let attrs = conn.get_window_attributes(window).ok()?.reply().ok()?;
    if attrs.class == WindowClass::INPUT_ONLY || attrs.map_state != MapState::VIEWABLE {
        return None;
    }

    let geom = conn.get_geometry(window).ok()?.reply().ok()?;
    let format = visual_formats
        .get(&attrs.visual)
        .copied()
        .filter(|format| format_depths.get(format) == Some(&geom.depth))
        .or_else(|| {
            Some(fallback_format)
                .filter(|format| *format != 0)
                .filter(|format| format_depths.get(format) == Some(&geom.depth))
        })?;
    Some(WindowEntry {
        pixmap: None,
        picture: None,
        surface_width: 0,
        surface_height: 0,
        format,
        depth: geom.depth,
        x: geom.x,
        y: geom.y,
        w: geom.width,
        h: geom.height,
        bw: geom.border_width,
        held: None,
        override_redirect: attrs.override_redirect,
        shadow: false,
        opacity: u16::MAX,
    })
}

pub(crate) fn create_surface(
    conn: &RustConnection,
    window: Window,
    entry: &mut WindowEntry,
) -> Result<()> {
    let pixmap = conn.generate_id()?;
    conn.composite_name_window_pixmap(window, pixmap)?.check()?;

    // Do not derive the Render destination size from cached window attributes
    // while the user is resizing. ConfigureNotify can be queued behind pointer
    // motion, while Composite has already replaced the backing pixmap. Query
    // the named pixmap itself and use its authoritative dimensions.
    let pixmap_geometry = match conn.get_geometry(pixmap) {
        Ok(cookie) => match cookie.reply() {
            Ok(geometry) => geometry,
            Err(error) => {
                let _ = conn.free_pixmap(pixmap);
                return Err(error.into());
            }
        },
        Err(error) => {
            let _ = conn.free_pixmap(pixmap);
            return Err(error.into());
        }
    };

    if pixmap_geometry.width == 0 || pixmap_geometry.height == 0 {
        let _ = conn.free_pixmap(pixmap);
        return Err(anyhow!(
            "Composite returned an empty named pixmap for {window:#x}"
        ));
    }

    let picture = match conn.generate_id() {
        Ok(picture) => picture,
        Err(error) => {
            let _ = conn.free_pixmap(pixmap);
            return Err(error.into());
        }
    };
    let picture_result = conn
        .render_create_picture(picture, pixmap, entry.format, &CreatePictureAux::new())
        .map_err(anyhow::Error::from)
        .and_then(|cookie| cookie.check().map_err(anyhow::Error::from));
    if let Err(error) = picture_result {
        let _ = conn.free_pixmap(pixmap);
        return Err(error);
    }

    let (interior_width, interior_height) =
        interior_size_from_pixmap(pixmap_geometry.width, pixmap_geometry.height, entry.bw);
    if entry.w != interior_width || entry.h != interior_height {
        tracing::debug!(
            window = window,
            cached_width = entry.w,
            cached_height = entry.h,
            pixmap_width = pixmap_geometry.width,
            pixmap_height = pixmap_geometry.height,
            border_width = entry.bw,
            "reconciled window geometry with the resized Composite pixmap"
        );
        entry.w = interior_width;
        entry.h = interior_height;
    }

    entry.surface_width = pixmap_geometry.width;
    entry.surface_height = pixmap_geometry.height;
    entry.pixmap = Some(pixmap);
    entry.picture = Some(picture);
    Ok(())
}

/// Convert the server-reported named pixmap dimensions into the window's
/// interior size. Composite backing pixmaps include the window border.
pub(crate) fn interior_size_from_pixmap(width: u16, height: u16, border_width: u16) -> (u16, u16) {
    let border = border_width.saturating_mul(2);
    (
        width.saturating_sub(border).max(1),
        height.saturating_sub(border).max(1),
    )
}

pub(crate) fn release_surface(conn: &RustConnection, entry: &mut WindowEntry) {
    if let Some(picture) = entry.picture.take() {
        let _ = conn.render_free_picture(picture);
    }
    if let Some(pixmap) = entry.pixmap.take() {
        let _ = conn.free_pixmap(pixmap);
    }
    entry.surface_width = 0;
    entry.surface_height = 0;
    entry.held = None;
}
