//! Which layers get a blur behind them.

use shojiwm_rs::ssd::{LayerKindSnapshot, WaylandLayerSnapshot};

/// Whether a blur behind `layer` can show. It costs a backdrop capture and a
/// 2-pass blur on every commit of that layer, so it is skipped where nothing
/// shows through: the Background layer, which has only the clear colour behind
/// it, and surfaces that cover a whole output (the wallpaper, MenuBackdrop's
/// click catcher, the start menu's 0.96 sheet, MinkaMon's opaque pad, the
/// leader-line and capture overlays). MinkaFX keeps it: its snap preview is a
/// translucent fill meant to frost what it covers, and it only gets here while
/// shown, since it sinks to the Background layer when idle.
pub fn wants_layer_blur(layer: &WaylandLayerSnapshot) -> bool {
    let namespace = layer.namespace.as_deref();
    if namespace == Some("no_blur") || layer.layer == LayerKindSnapshot::Background {
        return false;
    }
    let anchor = layer.anchor;
    let covers_output = anchor.top && anchor.bottom && anchor.left && anchor.right;
    !covers_output || namespace == Some("minka-fx")
}

#[cfg(test)]
mod tests {
    use super::wants_layer_blur;
    use shojiwm_rs::ssd::{
        LayerKindSnapshot, LayerPositionSnapshot, WaylandLayerSnapshot,
        window_model::{
            KeyboardInteractivitySnapshot, LayerAnchorSnapshot, LayerExclusiveZoneSnapshot,
            LayerMarginSnapshot,
        },
    };

    fn layer(namespace: &str, kind: LayerKindSnapshot, edges: [bool; 4]) -> WaylandLayerSnapshot {
        let [top, bottom, left, right] = edges;
        WaylandLayerSnapshot {
            pid: None,
            id: "layer".into(),
            namespace: Some(namespace.into()),
            layer: kind,
            output_name: "eDP-1".into(),
            position: LayerPositionSnapshot {
                x: 0,
                y: 0,
                width: 1536,
                height: 864,
            },
            anchor: LayerAnchorSnapshot {
                top,
                bottom,
                left,
                right,
            },
            exclusive_zone: LayerExclusiveZoneSnapshot::Neutral,
            exclusive_edge: None,
            margin: LayerMarginSnapshot {
                top: 0,
                right: 0,
                bottom: 0,
                left: 0,
            },
            keyboard_interactivity: KeyboardInteractivitySnapshot::None,
            desired_size: Default::default(),
        }
    }

    const ALL_EDGES: [bool; 4] = [true; 4];

    #[test]
    fn blurs_panels_and_popover_layers() {
        // A bar or side panel: anchored to three edges at most.
        assert!(wants_layer_blur(&layer(
            "quickshell",
            LayerKindSnapshot::Top,
            [true, false, true, true]
        )));
        assert!(wants_layer_blur(&layer(
            "quickshell",
            LayerKindSnapshot::Overlay,
            [false; 4]
        )));
    }

    #[test]
    fn skips_layers_nothing_shows_through() {
        // The wallpaper, and anything else on the Background layer.
        assert!(!wants_layer_blur(&layer(
            "quickshell",
            LayerKindSnapshot::Background,
            ALL_EDGES
        )));
        // Full-output click catchers, sheets and overlays.
        assert!(!wants_layer_blur(&layer(
            "quickshell",
            LayerKindSnapshot::Overlay,
            ALL_EDGES
        )));
        assert!(!wants_layer_blur(&layer(
            "minkamon-leaderlines",
            LayerKindSnapshot::Top,
            ALL_EDGES
        )));
        // The explicit opt-out still wins.
        assert!(!wants_layer_blur(&layer(
            "no_blur",
            LayerKindSnapshot::Top,
            [true, false, true, true]
        )));
    }

    #[test]
    fn minka_fx_keeps_its_frost_only_while_shown() {
        assert!(wants_layer_blur(&layer(
            "minka-fx",
            LayerKindSnapshot::Overlay,
            ALL_EDGES
        )));
        assert!(!wants_layer_blur(&layer(
            "minka-fx",
            LayerKindSnapshot::Background,
            ALL_EDGES
        )));
    }
}
