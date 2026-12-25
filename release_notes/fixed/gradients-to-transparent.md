gpui: Keep the color of a linear gradient that fades out to `transparent_black`.
It turned gray on the way, because the colors were mixed without their alpha.
All renderers now mix premultiplied colors, as CSS does.
