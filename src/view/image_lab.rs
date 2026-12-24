//! Image Lab debug screen (`--scene image-lab`): renders each
//! comparison row from `state::image_lab` with live decoded texture
//! dimensions under every panel.

use leaf_ui::{fade_in_layer, image_fade_key};
use rune::tok::{self, type_};
use rune::{Color, El, ImageFilter, ScrollSpec, SurfaceFit, TextStyle, Tx, col, el, row, text};

use crate::state::State;
use crate::state::image_lab::{ImageLab, LabRow, LabVariant};
use crate::view::theme;

fn variant_card(variant: &LabVariant, lab_row: &LabRow, t: &tok::Theme, label_first: bool) -> El {
    let [bw, bh] = lab_row.box_size;
    let dims = match variant.image.size() {
        Some([w, h]) => format!("decoded {w}×{h} px"),
        None => "decoding…".to_owned(),
    };
    let filter = if variant.nearest { "Nearest" } else { "Linear" };
    let labels = col().w(bw).gap(2.0)
        .child(
            text(variant.label.clone())
                .key(format!("{}-label", variant.key))
                .w_full()
                .font(TextStyle::new(13.0, 600.0))
                .color(t.text)
                .wrap(),
        )
        .child(
            text(format!("{filter} · {dims} · {}", variant.note))
                .key(format!("{}-dims", variant.key))
                .w_full()
                .font(type_::LABEL)
                .color(t.text_secondary)
                .wrap(),
        );
    let mut panel = el()
        .key(variant.key.clone())
        .size(bw, bh)
        .radius(8.0)
        .clip_rounded(8.0)
        .fill(Color::srgba(0x15171CFF));
    if variant.image.is_ready() && variant.image.error().is_none() {
        let mut img = el()
            .w_full()
            .h_full()
            .pixels_fit(variant.image.pixels(), SurfaceFit::Fill)
            .a11y_hidden();
        if variant.nearest {
            img = img.image_filter(ImageFilter::Nearest);
        }
        panel = panel.child(fade_in_layer(
            image_fade_key(format!("{}-img", variant.key), &variant.image),
            img,
        ));
    } else {
        panel = panel.center().child(
            text("decoding…".to_owned())
                .font(type_::LABEL)
                .color(t.text_secondary),
        );
    }
    let mut card = col().w(bw).gap(4.0);
    if label_first {
        card = card.child(labels).child(panel);
    } else {
        card = card.child(panel).child(labels);
    }
    card
}

fn row_el(lab_row: &LabRow, t: &tok::Theme) -> El {
    let mut out = col().key(format!("lab-row-{}", lab_row.key)).w_full().gap(8.0);
    let head = col().w_full().gap(3.0)
        .child(
            text(lab_row.title.clone())
                .key(format!("lab-row-{}-title", lab_row.key))
                .w_full()
                .font(TextStyle::new(16.0, 700.0))
                .color(t.text)
                .wrap(),
        )
        .child(
            text(lab_row.detail.clone())
                .key(format!("lab-row-{}-detail", lab_row.key))
                .w_full()
                .font(type_::LABEL)
                .color(t.text_secondary)
                .wrap(),
        );
    if lab_row.full_width {
        out = out.w_full().child(col().px(20.0).child(head));
        let mut panels = col().key(format!("lab-{}-panels", lab_row.key)).w_full().gap(14.0);
        for variant in &lab_row.variants {
            panels = panels.child(variant_card(variant, lab_row, t, true));
        }
        out = out.child(panels);
    } else {
        out = out
            .px(20.0)
            .child(head)
            .child(
                row().w_full().flex_wrap().gap(16.0).items_start()
                    .children(lab_row.variants.iter().map(|v| variant_card(v, lab_row, t, false))),
            );
    }
    out
}

pub(crate) fn image_lab_view(s: &State, cx: &rune::Cx<State>) -> El {
    let dark = s.settings.is_dark(cx.system_dark());
    let t = theme(dark);
    let mut inner = col().key("image-lab-scroll").w_full().grow(1.0).min_h(0.0)
        .scroll(ScrollSpec { stick_bottom: false })
        .pt(72.0)
        .pb(40.0)
        .gap(22.0)
        .child(
            col().key("image-lab-header").w_full().px(20.0).gap(4.0)
                .child(
                    text("Image Lab — Rune picture pipeline".to_owned())
                        .key("image-lab-title")
                        .font(TextStyle::new(22.0, 800.0))
                        .color(t.text),
                )
                .child(
                    text("Debug comparison surface (--scene image-lab). Synthetic detailed chart; left/right or top/bottom are the same content through different Rune decode and sampling paths. Labels show filter, live decoded texture size and source/target.")
                        .key("image-lab-subtitle")
                        .w_full()
                        .wrap()
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        );
    match &s.image_lab {
        Some(lab) => inner = lab_body(inner, lab, &t),
        None => {}
    }
    col().key("image-lab")
        .w_full()
        .h_full()
        .fill(t.bg)
        .on_layout_tx(|s: &mut State, r: [f32; 4], _tx: &mut Tx| {
            if let Some(lab) = &mut s.image_lab {
                lab.observe_width(r[2]);
            }
        })
        .child(inner)
}

fn lab_body(mut inner: El, lab: &ImageLab, t: &tok::Theme) -> El {
    if let Some(error) = &lab.error {
        inner = inner.child(
            col().w_full().px(20.0).child(
                text(format!("Lab build failed: {error}"))
                    .key("image-lab-error")
                    .font(type_::BODY)
                    .color(Color::srgba(0xFF6B7AFF)),
            ),
        );
    }
    if !lab.built {
        inner = inner.child(
            col().w_full().px(20.0).child(
                text("Preparing comparison images…".to_owned())
                    .key("image-lab-building")
                    .font(type_::BODY)
                    .color(t.text_secondary),
            ),
        );
    }
    for row_ in &lab.rows {
        inner = inner.child(row_el(row_, t));
    }
    inner
}
