import { defineMiddleware } from "astro:middleware";
import { urls } from "./data/site";

// Netlify and Learn publish independently. The docs workflow updates this PR alias
// on each deploy. Apply it to the rendered HTML so Markdown and copied prompts agree.
const { CONTEXT, REVIEW_ID } = process.env;
const preview =
  CONTEXT === "deploy-preview" && REVIEW_ID && /^\d+$/.test(REVIEW_ID)
    ? `https://golem-learn-pr-${REVIEW_ID}.vercel.app`
    : undefined;

export const onRequest = defineMiddleware(async (_, next) => {
  const response = await next();
  if (!preview || !response.headers.get("content-type")?.startsWith("text/html")) return response;

  const html = await response.text();
  return new Response(html.replaceAll(urls.docs, preview), response);
});
