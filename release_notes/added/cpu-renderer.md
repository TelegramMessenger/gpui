gpui_renderer_cpu: Add a renderer that draws scenes on the processor, for
machines without a GPU. It draws everything except custom passes and backdrop
effects, which are shaders.
