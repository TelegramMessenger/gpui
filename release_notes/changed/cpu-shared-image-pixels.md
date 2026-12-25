gpui, gpui_renderer_cpu: Without a GPU, draw images from their decoded pixels instead of
from a second copy of them. Images with straight alpha that are not opaque are still copied.
