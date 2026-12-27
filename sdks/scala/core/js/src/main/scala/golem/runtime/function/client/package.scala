package golem.runtime.function

package object client {
  export golem.runtime.tool.client.{
    ToolResultDecoder as FunctionResultDecoder,
    ToolRpcClient as FunctionRpcClient,
    ToolRpcConstructionException as FunctionRpcConstructionException
  }
}
