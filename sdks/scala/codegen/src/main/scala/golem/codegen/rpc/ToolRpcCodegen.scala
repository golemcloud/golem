/*
 * Copyright 2024-2026 Golem Cloud
 *
 * Licensed under the Golem Source License v1.1 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://license.golem.cloud/LICENSE
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package golem.codegen.rpc

import golem.codegen.discovery.SourceDiscovery
import golem.codegen.rpc.ToolProjectionIR._
import golem.codegen.rpc.ToolProjectionRendering.AmbientClient

import scala.collection.mutable

/**
 * Code generator for typed tool RPC clients.
 *
 * For every discovered `@toolDefinition` trait `T` this writes `TClient.scala`
 * containing:
 *   - `trait TClient` with one method per tool command (the agent-author call
 *     surface: leaf commands return `Future[Either[ToolError[E], Result]]`,
 *     subtree commands return child client values carrying the inherited
 *     canonical-input prefix)
 *   - `object TClient` with `toolName`, `apply()`, the lazily cached tool
 *     descriptor / per-command canonical input models / error schemas, and the
 *     SDK-internal client and subtree-wrapper classes
 *
 * The generated code mirrors the Rust SDK's client macro: `InvocationContext`
 * parameters are excluded, stdout parameters move into the result tuple, stdin
 * stays a parameter, root-level global arguments are inherited by subcommand
 * signatures, and subtree navigation packs inherited globals into the
 * canonical-input prefix of the child call.
 */
object ToolRpcCodegen {

  final case class GeneratedFile(relativePath: String, content: String)

  final case class Warning(message: String)

  final case class Result(
    files: Seq[GeneratedFile],
    warnings: Seq[Warning],
    errors: Seq[ToolProjectionIR.Error] = Nil
  )

  def generate(
    tools: List[SourceDiscovery.ToolTrait],
    existingObjects: Seq[SourceDiscovery.ExistingObject]
  ): Result = {
    val projection = ToolProjectionIR.build(tools)
    generateFromIR(projection.tools, existingObjects).copy(errors = projection.errors)
  }

  private[codegen] def generateFromIR(
    surfaces: List[Tool],
    existingObjects: Seq[SourceDiscovery.ExistingObject]
  ): Result = {
    val warnings = List.newBuilder[Warning]
    val files    = List.newBuilder[GeneratedFile]

    val existingByFqn: Set[String] = existingObjects.map { obj =>
      if (obj.pkg.isEmpty) obj.name else s"${obj.pkg}.${obj.name}"
    }.toSet

    surfaces.foreach { tool =>
      val clientName = s"${tool.name}Client"
      val clientFqn  = if (tool.pkg.isEmpty) clientName else s"${tool.pkg}.$clientName"

      if (existingByFqn.contains(clientFqn)) {
        warnings += Warning(
          s"Skipping tool RPC client generation for ${tool.fqn}: " +
            s"object $clientFqn already exists. Remove the handwritten client to enable codegen."
        )
      } else {
        val generator   = new FileGenerator(tool, surfaces, warnings)
        val content     = generator.generate()
        val packagePath =
          if (tool.pkg.isEmpty) ""
          else tool.pkg.replace('.', '/') + "/"
        files += GeneratedFile(s"$packagePath$clientName.scala", content)
      }
    }

    Result(files = files.result(), warnings = warnings.result())
  }

  private def pascalCase(input: String): String = {
    val out        = new StringBuilder
    var capitalize = true
    input.foreach { ch =>
      if (ch == '_' || ch == '-') capitalize = true
      else if (capitalize) {
        out ++= ch.toUpper.toString
        capitalize = false
      } else out += ch
    }
    out.result()
  }

  // ── Return shape resolution ────────────────────────────────────────────────

  private final class FileGenerator(
    root: Tool,
    allTools: List[Tool],
    warnings: mutable.Builder[Warning, List[Warning]]
  ) {
    private val clientName = s"${root.name}Client"

    private def localName(base: String): String = {
      val reserved = allTools.flatMap(_.methods).flatMap(m => m.name :: m.params.map(_.ident)).toSet
      var name     = base
      var index    = 2
      while (reserved(name)) { name = base + index; index += 1 }
      name
    }

    private val lookupName = localName("__lookupName")

    private val wrapperDefs     = mutable.ListBuffer.empty[String]
    private val resultDecoders  = mutable.ListBuffer.empty[String]
    private val toolsByFqn      = allTools.map(tool => tool.fqn -> tool).toMap
    private val requiredImports = ToolProjectionIR
      .reachableTools(root, toolsByFqn)
      .filter(_.ambientImportsRequired)
      .flatMap(_.projectionImports)
      .distinct

    // ── Rendering ────────────────────────────────────────────────────────────

    private def paramDecl(param: Param): String =
      s"${param.ident}: ${ToolProjectionRendering.paramType(param, AmbientClient)}"

    private def keptLeafParams(tool: Tool, m: Method, omitted: List[String]): List[Param] =
      (inheritedRootParams(tool, m) ++ m.params).filter { p =>
        !p.isInvocationContext && !p.isStdout && !p.isStderr && !omittedMatches(tool, m, p, omitted)
      }

    private def keptSubtreeParams(tool: Tool, m: Method, omitted: List[String]): List[Param] =
      (inheritedRootParams(tool, m) ++ m.params).filter { p =>
        !p.isInvocationContext && !omittedMatches(tool, m, p, omitted)
      }

    private def okResultType(okType: Option[String]): String =
      okType.getOrElse("_root_.scala.Unit")

    private def leafReturnType(shape: LeafReturn): String = {
      val err = shape.errType.getOrElse("_root_.scala.Nothing")
      val ok  = okResultType(shape.okType)
      if (shape.hasStdout || shape.hasStderr)
        s"_root_.scala.Either[_root_.golem.tool.ToolError[$err], _root_.golem.tool.ToolInvocation[$err, $ok]]"
      else
        s"_root_.scala.concurrent.Future[_root_.scala.Either[_root_.golem.tool.ToolError[$err], $ok]]"
    }

    private def handleType(shape: LeafReturn): String = {
      val err = shape.errType.getOrElse("_root_.scala.Nothing")
      s"_root_.golem.runtime.rpc.Invocation[_root_.scala.Either[_root_.golem.tool.ToolError[$err], ${okResultType(shape.okType)}]]"
    }

    private def acceptedType(shape: LeafReturn): String = {
      val err = shape.errType.getOrElse("_root_.scala.Nothing")
      s"_root_.scala.concurrent.Future[_root_.scala.Either[_root_.golem.tool.ToolError[$err], ${handleType(shape)}]]"
    }

    private def acceptanceNames(tool: Tool, method: Method): List[String] = {
      val used = mutable.Set(tool.methods.map(_.name): _*)
      tool.methods.flatMap { m =>
        m.returnShape match {
          case _: LeafReturn =>
            val names = List("Trigger", "ScheduleAt", "Invocation").map { suffix =>
              val base  = m.name + suffix
              var name  = base
              var index = 2
              while (used(name)) { name = base + index; index += 1 }
              used += name
              name
            }
            if (m.name == method.name) names else Nil
          case _ => Nil
        }
      }
    }

    private def acceptanceSignatures(
      tool: Tool,
      m: Method,
      shape: LeafReturn,
      omitted: List[String],
      indent: String
    ): String = {
      val kept           = keptLeafParams(tool, m, omitted)
      val names          = acceptanceNames(tool, m)
      val scheduleParams =
        (kept.filterNot(_.isStdin).map(paramDecl) :+ s"${localName("__at")}: _root_.golem.Datetime").mkString(", ")
      s"""${indent}def ${names(0)}(${kept.map(paramDecl).mkString(", ")}): ${acceptedType(shape)}
${indent}def ${names(1)}($scheduleParams): ${acceptedType(shape)}
${indent}def ${names(2)}(id: _root_.golem.InvocationId): ${handleType(shape)}"""
    }

    private def acceptanceMethods(
      tool: Tool,
      m: Method,
      shape: LeafReturn,
      omitted: List[String],
      schemaPath: List[String],
      isWrapper: Boolean,
      indent: String
    ): String = {
      val kept         = keptLeafParams(tool, m, omitted)
      val atName       = localName("__at")
      val graphName    = localName("__graph")
      val inputName    = localName("__input")
      val resultName   = localName("__r")
      val path         = ToolProjectionRendering.commandPath(None, schemaPath)
      val err          = shape.errType.getOrElse("_root_.scala.Nothing")
      val ok           = okResultType(shape.okType)
      val errorDecoder = shape.errType
        .map(e => s"_root_.golem.runtime.macros.ToolErrorSchemaDerivation.wireDecoder[$e]")
        .getOrElse("_ => _root_.scala.Left(\"unexpected remote tool error\")")
      val decoder = shape.okType
        .map(t =>
          s"_root_.golem.tool.WireToolClientRuntime.decodeValue($resultName, _root_.golem.schema.wire.ConcreteCodec.derived[$t])"
        )
        .getOrElse(s"_root_.golem.tool.WireToolClientRuntime.decodeUnit($resultName)")
      val declaredResult = shape.okType
        .map(t => s"_root_.scala.Some(_root_.golem.schema.wire.ConcreteCodec.derived[$t].graph)")
        .getOrElse("_root_.scala.None")
      val resultDecoder = localName(s"__resultDecoder${resultDecoders.size}_")
      resultDecoders +=
        s"  private val $resultDecoder = _root_.golem.runtime.tool.client.ToolResultDecoder.wire($declaredResult)"
      val input = if (isWrapper) {
        val fields = kept.filterNot(isStreamParam).map(wireField(tool, m, _))
        s"_root_.golem.tool.WireToolClientRuntime.inputFields($graphName, __inheritedPrefix ++ ${listExpr(fields, s"$indent ")})"
      } else {
        val (codec, value) = wireInput(tool, m, kept)
        s"_root_.golem.tool.WireToolClientRuntime.input($codec, $graphName, $value)"
      }
      val graph          = s"_root_.golem.runtime.macros.WireToolMacro.inputGraph[${macroTypeRef(root)}]($path)"
      val stdin          = kept.find(_.isStdin).map(p => s"_root_.scala.Some(${p.ident})").getOrElse("_root_.scala.None")
      val names          = acceptanceNames(tool, m)
      val scheduleParams =
        (kept.filterNot(_.isStdin).map(paramDecl) :+ s"$atName: _root_.golem.Datetime").mkString(", ")
      val schedule =
        if (kept.exists(_.isStdin))
          "_root_.scala.concurrent.Future.successful(_root_.scala.Left(_root_.golem.tool.ToolError.InvalidInput(\"scheduled command requires stdin\")))"
        else
          s"_root_.golem.runtime.tool.client.ToolRpcClient.scheduleWire[$err, $ok](this.$lookupName, $atName, $path, $inputName, $resultDecoder, $errorDecoder)($resultName => $decoder)"
      val scheduleBody =
        if (kept.exists(_.isStdin)) schedule
        else s"val $graphName = $graph\n$indent  val $inputName = $input\n$indent  $schedule"
      s"""${indent}def ${names(0)}(${kept.map(paramDecl).mkString(", ")}): ${acceptedType(shape)} = {
$indent  val $graphName = $graph
$indent  val $inputName = $input
$indent  _root_.golem.runtime.tool.client.ToolRpcClient.triggerWire[$err, $ok](this.$lookupName, $path, $inputName, $stdin, $resultDecoder, $errorDecoder)($resultName => $decoder)
$indent}

${indent}def ${names(1)}($scheduleParams): ${acceptedType(shape)} = {
$indent  $scheduleBody
$indent}

${indent}def ${names(2)}(id: _root_.golem.InvocationId): ${handleType(shape)} =
$indent  _root_.golem.runtime.tool.client.ToolRpcClient.getWire[$err, $ok](id, $resultDecoder, $errorDecoder)($resultName => $decoder)"""
    }

    private def macroTypeRef(tool: Tool): String =
      if (tool.pkg.isEmpty) tool.name else s"_root_.${tool.fqn}"

    private def wireField(tool: Tool, method: Method, param: Param): String = {
      val name  = canonicalValueName(tool, method, param)
      val codec =
        if (isCountFlag(param))
          "_root_.golem.schema.wire.ConcreteCodec.uint.xmap[Int](_.value.toInt, v => _root_.golem.UInt(v.toLong))"
        else s"_root_.golem.schema.wire.ConcreteCodec.derived[${param.typeExpr}]"
      s"""_root_.golem.tool.WireToolInputField("$name", $codec.asInstanceOf[_root_.golem.schema.wire.ConcreteCodec[Any]], ${param.ident})"""
    }

    private def listExpr(entries: List[String], indent: String): String =
      if (entries.isEmpty) "_root_.scala.Nil"
      else
        entries.mkString(s"_root_.scala.List(\n$indent  ", s",\n$indent  ", s"\n$indent)")

    private def wireInput(tool: Tool, method: Method, kept: List[Param]): (String, String) = {
      val values = kept.filterNot(isStreamParam)
      val fields = values.map { p =>
        val codec =
          if (isCountFlag(p))
            "_root_.golem.schema.wire.ConcreteCodec.uint.xmap[Int](_.value.toInt, v => _root_.golem.UInt(v.toLong))"
          else s"_root_.golem.schema.wire.ConcreteCodec.derived[${p.typeExpr}]"
        s"""("${canonicalValueName(
            tool,
            method,
            p
          )}", $codec.asInstanceOf[_root_.golem.schema.wire.ConcreteCodec[Any]])"""
      }
      val valueType =
        if (values.isEmpty) "_root_.scala.Unit"
        else if (values.size == 1) values.head.typeExpr
        else values.map(_.typeExpr).mkString("(", ", ", ")")
      val valueExpr =
        if (values.isEmpty) "()"
        else if (values.size == 1) values.head.ident
        else values.map(_.ident).mkString("(", ", ", ")")
      val from =
        if (values.isEmpty) "_ => ()"
        else if (values.size == 1) s"_.head.asInstanceOf[$valueType]"
        else values.indices.map(i => s"v($i).asInstanceOf[${values(i).typeExpr}]").mkString("v => (", ", ", ")")
      val to =
        if (values.isEmpty) "_ => _root_.scala.Vector.empty"
        else if (values.size == 1) "v => _root_.scala.Vector(v)"
        else values.indices.map(i => s"v._${i + 1}").mkString("v => _root_.scala.Vector(", ", ", ")")
      val codec =
        s"_root_.golem.schema.wire.ConcreteCodec.record(_root_.scala.Vector(${fields.mkString(", ")})).xmap[$valueType]($from, $to)"
      (codec, valueExpr)
    }

    /**
     * Renders one leaf command method. `contextId` is empty for the root
     * client, otherwise the wrapper path (used for cache val naming);
     * `isWrapper` selects the dynamic (inherited-prefix) input path.
     */
    private def leafMethod(
      tool: Tool,
      m: Method,
      shape: LeafReturn,
      omitted: List[String],
      commandPrefix: List[String],
      isWrapper: Boolean,
      indent: String
    ): String = {
      val kept    = keptLeafParams(tool, m, omitted)
      val stdin   = m.params.find(_.isStdin)
      val retType = leafReturnType(shape)

      val schemaPath      = commandPrefix ++ m.localCommandPath
      val commandPathExpr = ToolProjectionRendering.commandPath(None, schemaPath)

      val stdinExpr = stdin.map(p => s"_root_.scala.Some(${p.ident})").getOrElse("_root_.scala.None")

      val paramDecls = kept.map(paramDecl).mkString(", ")

      if (!isWrapper) {
        val (codec, value) = wireInput(tool, m, kept)
        val errorDecoder   = shape.errType match {
          case Some(err) =>
            s"_root_.golem.runtime.macros.ToolErrorSchemaDerivation.wireDecoder[$err]"
          case None => "_ => _root_.scala.Left(\"unexpected remote tool error\")"
        }
        val wireDecode = shape.okType match {
          case Some(ok) =>
            s"_root_.golem.tool.WireToolClientRuntime.decodeValue(__r, _root_.golem.schema.wire.ConcreteCodec.derived[$ok])"
          case None => "_root_.golem.tool.WireToolClientRuntime.decodeUnit(__r)"
        }
        val call =
          if (shape.hasStdout || shape.hasStderr)
            s"_root_.golem.tool.WireToolClientRuntime.start(__wireTransport, $commandPathExpr, __input, $stdinExpr, ${shape.hasStdout}, ${shape.hasStderr}, $errorDecoder)(__r => $wireDecode)"
          else
            s"_root_.golem.tool.WireToolClientRuntime.complete(_root_.golem.tool.WireToolClientRuntime.run(__wireTransport, $commandPathExpr, __input, $stdinExpr, $errorDecoder))(__r => $wireDecode)"
        return s"""${indent}def ${m.name}(${kept.map(paramDecl).mkString(", ")}): $retType = {
$indent  val __graph = _root_.golem.runtime.macros.WireToolMacro.inputGraph[${macroTypeRef(
            tool
          )}](${ToolProjectionRendering
            .stringList(schemaPath)})
$indent  val __input = _root_.golem.tool.WireToolClientRuntime.input($codec, __graph, $value)
$indent  $call
$indent}

${acceptanceMethods(tool, m, shape, omitted, schemaPath, isWrapper, indent)}"""
      }

      val fields       = kept.filterNot(isStreamParam).map(wireField(tool, m, _))
      val errorDecoder = shape.errType match {
        case Some(err) => s"_root_.golem.runtime.macros.ToolErrorSchemaDerivation.wireDecoder[$err]"
        case None      => "_ => _root_.scala.Left(\"unexpected remote tool error\")"
      }
      val wireDecode = shape.okType match {
        case Some(ok) =>
          s"_root_.golem.tool.WireToolClientRuntime.decodeValue(__r, _root_.golem.schema.wire.ConcreteCodec.derived[$ok])"
        case None => "_root_.golem.tool.WireToolClientRuntime.decodeUnit(__r)"
      }
      val call =
        if (shape.hasStdout || shape.hasStderr)
          s"_root_.golem.tool.WireToolClientRuntime.start(__wireTransport, $commandPathExpr, __input, $stdinExpr, ${shape.hasStdout}, ${shape.hasStderr}, $errorDecoder)(__r => $wireDecode)"
        else
          s"_root_.golem.tool.WireToolClientRuntime.complete(_root_.golem.tool.WireToolClientRuntime.run(__wireTransport, $commandPathExpr, __input, $stdinExpr, $errorDecoder))(__r => $wireDecode)"
      s"""${indent}def ${m.name}($paramDecls): $retType = {
$indent  val __graph = _root_.golem.runtime.macros.WireToolMacro.inputGraph[${macroTypeRef(root)}]($commandPathExpr)
$indent  val __input = _root_.golem.tool.WireToolClientRuntime.inputFields(__graph, __inheritedPrefix ++ ${listExpr(
          fields,
          s"$indent "
        )})
$indent  $call
$indent}

${acceptanceMethods(tool, m, shape, omitted, schemaPath, isWrapper, indent)}"""
    }

    /** Renders one subtree navigation method and its child wrapper class. */
    private def subtreeMethod(
      tool: Tool,
      m: Method,
      child: Tool,
      omitted: List[String],
      pathClasses: List[String],
      commandPath: List[String],
      visited: Set[String],
      isWrapper: Boolean,
      indent: String
    ): Option[String] = {
      if (visited.contains(child.fqn)) {
        warnings += Warning(
          s"Skipping subtree client method ${tool.fqn}.${m.name}: subtree cycle through ${child.fqn}."
        )
        return None
      }

      val kept = keptSubtreeParams(tool, m, omitted)
      // Subtree navigation always pushes the method's own command name (the
      // implicit-body method cannot be a subtree method, so the tool-name
      // special case never applies here).
      val wrapperName = (pathClasses :+ pascalCase(m.name)).mkString + "Client"

      // Prefix packing order mirrors the Rust client: inherited globals then
      // own parameters, each group with flags after non-flags.
      val prefixParams = {
        val inherited = inheritedRootParams(tool, m).sortBy(p => if (isFlagParam(p)) 1 else 0)
        val own       = m.params.sortBy(p => if (isFlagParam(p)) 1 else 0)
        (inherited ++ own).filter { p =>
          !p.isInvocationContext && !isStreamParam(p) && !omittedMatches(tool, m, p, omitted)
        }
      }
      val prefixEntries = prefixParams.map(wireField(tool, m, _))

      val basePrefix = if (isWrapper) "__inheritedPrefix ++ " else ""
      val prefixExpr =
        if (prefixEntries.isEmpty) {
          if (isWrapper) "__inheritedPrefix" else "_root_.scala.Nil"
        } else s"$basePrefix${listExpr(prefixEntries, s"$indent ")}"
      val fullCommandPath = commandPath ++ m.localCommandPath
      val childOmitted    = childOmittedSurfaces(tool, m, omitted)
      generateWrapper(
        child,
        childOmitted,
        pathClasses :+ pascalCase(m.name),
        fullCommandPath,
        visited + child.fqn
      )

      val paramDecls = kept.map(paramDecl).mkString(", ")

      Some(
        s"""${indent}def ${m.name}($paramDecls): $clientName.$wrapperName = {
$indent  val __prefix = $prefixExpr
$indent  new $clientName.$wrapperName(
$indent    this.$lookupName,
$indent    __wireTransport,
$indent    __prefix
$indent  )
$indent}"""
      )
    }

    /**
     * Renders the abstract signature of one method for the root client trait.
     */
    private def traitSignature(tool: Tool, m: Method): Option[String] =
      m.returnShape match {
        case SubtreeReturn(childFqn) =>
          val child = toolsByFqn(childFqn)
          if (allVisited.contains(child.fqn)) None
          else {
            val kept        = keptSubtreeParams(tool, m, Nil)
            val wrapperName = pascalCase(m.name) + "Client"
            Some(s"  def ${m.name}(${kept.map(paramDecl).mkString(", ")}): $clientName.$wrapperName")
          }
        case shape: LeafReturn =>
          val kept = keptLeafParams(tool, m, Nil)
          Some(
            s"  def ${m.name}(${kept.map(paramDecl).mkString(", ")}): ${leafReturnType(shape)}\n${acceptanceSignatures(tool, m, shape, Nil, "  ")}"
          )
      }

    /** Trait fqns whose subtree methods were cut because of a cycle. */
    private val allVisited = mutable.Set.empty[String]

    private def generateWrapper(
      tool: Tool,
      omitted: List[String],
      pathClasses: List[String],
      commandPath: List[String],
      visited: Set[String]
    ): Unit = {
      val wrapperName = pathClasses.mkString + "Client"
      val methods     = tool.methods.flatMap { m =>
        m.returnShape match {
          case SubtreeReturn(childFqn) =>
            val child = toolsByFqn(childFqn)
            subtreeMethod(
              tool,
              m,
              child,
              omitted,
              pathClasses,
              commandPath,
              visited,
              isWrapper = true,
              indent = "    "
            )
          case shape: LeafReturn =>
            Some(
              leafMethod(
                tool,
                m,
                shape,
                omitted,
                commandPath,
                isWrapper = true,
                indent = "    "
              )
            )
        }
      }

      wrapperDefs += s"""  final class $wrapperName private[$clientName] (
    private val $lookupName: _root_.scala.Predef.String,
    __wireTransport: _root_.golem.tool.WireToolRpcTransport,
    __inheritedPrefix: _root_.scala.List[_root_.golem.tool.WireToolInputField]
  ) {
${methods.mkString("\n\n")}
  }"""
    }

    def generate(): String = {
      // Render root method impls first so cache vals and wrappers are collected.
      val rootImpls = root.methods.flatMap { m =>
        m.returnShape match {
          case SubtreeReturn(childFqn) =>
            val child = toolsByFqn(childFqn)
            subtreeMethod(
              tool = root,
              m = m,
              child = child,
              omitted = Nil,
              pathClasses = Nil,
              commandPath = Nil,
              visited = Set(root.fqn),
              isWrapper = false,
              indent = "    "
            ) match {
              case Some(impl) => Some(impl)
              case None       =>
                allVisited.add(child.fqn)
                None
            }
          case shape: LeafReturn =>
            Some(leafMethod(root, m, shape, Nil, Nil, isWrapper = false, indent = "    "))
        }
      }

      val signatures = root.methods.flatMap(traitSignature(root, _))

      val sb = new StringBuilder

      if (root.pkg.nonEmpty) {
        sb.append(s"package ${root.pkg}\n\n")
      }
      if (requiredImports.nonEmpty) {
        requiredImports.foreach(importStatement => sb.append(importStatement).append("\n"))
        sb.append("\n")
      }

      sb.append("/** Generated by Golem tool RPC codegen. Do not edit. */\n")
      sb.append(s"trait $clientName {\n")
      signatures.foreach(s => sb.append(s + "\n"))
      sb.append("}\n\n")

      sb.append(s"object $clientName {\n\n")
      sb.append(s"""  val toolName: _root_.scala.Predef.String = "${root.toolName}"\n\n""")
      sb.append("  def functionName: _root_.scala.Predef.String = toolName\n\n")
      if (resultDecoders.nonEmpty) sb.append(resultDecoders.mkString("", "\n", "\n\n"))
      sb.append(s"  def apply(): $clientName = apply(toolName)\n\n")
      sb.append(s"  def apply(lookupName: _root_.scala.Predef.String): $clientName = new Root(lookupName)\n\n")

      sb.append(
        s"  private final class Root(private val $lookupName: _root_.scala.Predef.String) extends $clientName {\n"
      )
      sb.append(
        "    private val __wireTransport: _root_.golem.tool.WireToolRpcTransport =\n" +
          s"      _root_.golem.runtime.tool.client.ToolRpcClient.wireTransport(this.$lookupName)\n\n"
      )
      sb.append(rootImpls.mkString("\n\n"))
      sb.append("\n  }\n")

      wrapperDefs.foreach { w =>
        sb.append("\n")
        sb.append(w)
        sb.append("\n")
      }

      sb.append("}\n")
      sb.toString
    }
  }
}
