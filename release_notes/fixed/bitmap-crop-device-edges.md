gpui: Keep bitmap crops aligned with the original image when each source
pixel maps to one display pixel. At fractional display scales, `ObjectFit::Cover`
could shift the image by one pixel.
