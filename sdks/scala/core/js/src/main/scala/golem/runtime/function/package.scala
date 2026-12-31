package golem.runtime

package object function {
  export golem.runtime.tool.{
    JsMiddlewareInputStream,
    JsMiddlewareOutputStream,
    JsToolInputStream as JsFunctionInputStream,
    JsToolOutputStream as JsFunctionOutputStream,
    ToolInvocationResult as FunctionInvocationResult
  }
}
