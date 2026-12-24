use crate::wgpu_renderer::positive_surface_dim;

#[test]
fn positive_surface_dim_prevents_negative_wraparound_to_max_texture_size() {
    let max_texture_size = 8192u32;
    for negative in [i32::MIN, -100, -1, 0] {
        let requested = positive_surface_dim(negative);
        assert_eq!(requested, 0);
        assert_eq!(requested.min(max_texture_size).max(1), 1);
        assert_eq!(requested.min(max_texture_size), requested);
    }
    assert_eq!(positive_surface_dim(1920).min(max_texture_size).max(1), 1920);
    assert_eq!(
        positive_surface_dim(10_000).min(max_texture_size).max(1),
        max_texture_size
    );
}
