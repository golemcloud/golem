import * as Root from '../dist/index.mjs';
import * as Middleware from '../dist/middleware.mjs';

declare const metadata: Root.UniversalToolMiddlewareInvocation['toolMetadata'];
declare const input: Root.UniversalToolMiddlewareInvocation['input'];
declare const principal: Root.UniversalToolMiddlewareInvocation['principal'];
declare const context: Root.UniversalToolMiddlewareContext;
declare const middlewarePrincipal: Middleware.UniversalToolMiddlewareInvocation['principal'];
declare const middlewareContext: Middleware.UniversalToolMiddlewareContext;

const request = {
  toolName: 'example',
  toolMetadata: metadata,
  commandPath: [],
  input,
  principal,
};
const rootRequest: Root.UniversalToolMiddlewareInvocation = request;
const middlewareRequest: Middleware.UniversalToolMiddlewareInvocation = {
  ...request,
  principal: middlewarePrincipal,
};
const functionRequest: Middleware.UniversalFunctionMiddlewareInvocation = middlewareRequest;

const invoke: Root.UniversalToolMiddlewareInvoke = () => ({});
invoke(request, context);
const rootOptions: Root.UniversalToolMiddlewareOptions<'example'> = {
  name: 'example',
  invoke,
};
rootOptions.invoke(request, context);
Root.universalToolMiddleware(rootOptions);
const options: Middleware.UniversalToolMiddlewareOptions<'example'> = {
  name: 'example',
  invoke: () => ({}),
};
options.invoke(middlewareRequest, middlewareContext);
Middleware.universalFunctionMiddleware(options);

Root.universalToolMiddleware({
  name: 'root-callback',
  invoke(invocation) {
    const name: string = invocation.functionName;
    const tool: typeof metadata = invocation.functionMetadata;
    const view: Root.UniversalToolMiddlewareInvocationView = invocation;
    void [name, tool, view];
    return {};
  },
});
Middleware.universalFunctionMiddleware({
  name: 'middleware-callback',
  invoke(invocation) {
    const view: Middleware.UniversalFunctionMiddlewareInvocationView = invocation;
    const name: string = view.functionName;
    const tool: typeof metadata = view.functionMetadata;
    void [name, tool];
    return {};
  },
});

void [rootRequest, middlewareRequest, functionRequest];
