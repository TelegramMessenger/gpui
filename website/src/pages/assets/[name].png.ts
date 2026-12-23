import type { APIRoute, GetStaticPaths } from "astro";

const screenshots = import.meta.glob<string>(
  "../../../../docs/src/assets/*.png",
  {
    query: "?inline",
    import: "default",
    eager: true,
  },
);

export const getStaticPaths = (() =>
  Object.entries(screenshots).map(([path, src]) => ({
    params: { name: path.slice(path.lastIndexOf("/") + 1, -".png".length) },
    props: { src },
  }))) satisfies GetStaticPaths;

export const GET: APIRoute = ({ props }) => fetch(props.src);
