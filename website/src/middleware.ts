import { defineMiddleware } from "astro:middleware";
import { urls } from "./data/site";

// Netlify and Learn publish independently. The docs workflow updates this PR alias
// on each deploy. Keep rendered pages, copied prompts and the agent index in sync.
const { CONTEXT, REVIEW_ID } = process.env;
const preview =
  CONTEXT === "deploy-preview" && REVIEW_ID && /^\d+$/.test(REVIEW_ID)
    ? `https://golem-learn-pr-${REVIEW_ID}.vercel.app`
    : undefined;

export const onRequest = defineMiddleware(async (_, next) => {
  const response = await next();
  const type = response.headers.get("content-type");
  if (!preview || !(type?.startsWith("text/html") || type?.startsWith("text/plain")))
    return response;

  const text = await response.text();
  return new Response(text.replaceAll(urls.docs, preview), response);
});
