use std::f32::consts::PI;

/// The linear easing function, or delta itself
pub fn linear(delta: f32) -> f32 {
    delta
}

/// The quadratic easing function, delta * delta
pub fn quadratic(delta: f32) -> f32 {
    delta * delta
}

/// The quadratic ease-in-out function, which starts and ends slowly but speeds up in the middle
pub fn ease_in_out(delta: f32) -> f32 {
    if delta < 0.5 {
        2.0 * delta * delta
    } else {
        let x = -2.0 * delta + 2.0;
        1.0 - x * x / 2.0
    }
}

/// The Quint ease-out function, which starts quickly and decelerates to a stop
pub fn ease_out_quint() -> impl Fn(f32) -> f32 {
    move |delta| 1.0 - (1.0 - delta).powi(5)
}

/// A heartbeat: a strong beat, a weaker one, then a rest. Starts and ends at 0 and peaks at 1.
pub fn heartbeat(delta: f32) -> f32 {
    let beat = |center: f32, width: f32, height: f32| {
        let x = (delta - center) / width;
        height * (-x * x).exp()
    };
    beat(0.2, 0.06, 1.0) + beat(0.4, 0.05, 0.58)
}

/// Apply the given easing function, first in the forward direction and then in the reverse direction
pub fn bounce(easing: impl Fn(f32) -> f32) -> impl Fn(f32) -> f32 {
    move |delta| {
        if delta < 0.5 {
            easing(delta * 2.0)
        } else {
            easing((1.0 - delta) * 2.0)
        }
    }
}

/// A custom easing function for pulsating alpha that slows down as it approaches 0.1
pub fn pulsating_between(min: f32, max: f32) -> impl Fn(f32) -> f32 {
    let min = f64::from(min);
    let max = f64::from(max);

    move |delta| {
        // Use a combination of sine and cubic functions for a more natural breathing rhythm
        let t = (delta * 2.0 * PI).sin();
        let breath = (t * t * t + t) / 2.0;

        // Map the breath to our desired alpha range
        let normalized_alpha = (breath + 1.0) / 2.0;

        let weight = f64::from(normalized_alpha);
        (min * (1.0 - weight) + max * weight) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::pulsating_between;

    #[test]
    fn pulsating_between_reaches_both_opacity_bounds() {
        let min = 0.04;
        let max = 0.24;
        let easing = pulsating_between(min, max);

        assert_eq!(easing(0.75), min);
        assert_eq!(easing(0.25), max);
    }
}
