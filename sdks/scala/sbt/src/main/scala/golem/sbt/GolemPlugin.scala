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

package golem.sbt

import sbt._
import sbt.Keys._
import sbt.complete.Parsers.spaceDelimited

import java.io.ByteArrayOutputStream
import java.io.FileOutputStream
import java.nio.file.Paths
import java.security.MessageDigest

import org.scalajs.linker.interface.{ModuleInitializer, Report}
import org.scalajs.sbtplugin.ScalaJSPlugin
import org.scalafmt.interfaces.Scalafmt

import golem.codegen.autoregister.AutoRegisterCodegen
import golem.codegen.discovery.SourceDiscovery
import golem.codegen.pipeline.CodegenPipeline

/**
 * sbt plugin for Golem-related build wiring.
 *
 * Currently this provides Scala.js agent auto-registration generation, so
 * user-land code never needs to write/maintain a `RegisterAgents` list.
 *
 * The plugin scans Scala sources for `@agentImplementation` classes and
 * generates an exported Scala.js entrypoint (`__golemRegisterAgents`) that
 * registers them.
 */
object GolemPlugin extends AutoPlugin {

  private final case class GuestArtifact(fileName: String) {

    /**
     * The name table that `wasm-rquickjs decode-names` reads for components
     * built from this template.
     */
    def nameTableFileName: String = fileName.stripSuffix(".wasm") + ".names.json"
  }

  private val AgentGuestArtifact          = GuestArtifact("agent_guest.wasm")
  private val OplogProcessorGuestArtifact = GuestArtifact("oplog_processor_guest.wasm")
  private val guestArtifact               = settingKey[GuestArtifact]("The embedded WASM for this component's guest role.")

  private lazy val scalafmt: Scalafmt = Scalafmt.create(getClass.getClassLoader)

  private def formatCode(content: String, configFile: File, fileName: String): String =
    scalafmt.format(configFile.toPath, Paths.get(fileName), content)

  private def sha256(bytes: Array[Byte]): Array[Byte] = {
    val md = MessageDigest.getInstance("SHA-256")
    md.update(bytes)
    md.digest()
  }

  private def sameSha256(file: File, expectedSha: Array[Byte]): Boolean =
    file.exists() && file.length() > 0 && java.util.Arrays.equals(sha256(IO.readBytes(file)), expectedSha)

  /**
   * Returns the only module in the linker output. A Golem component loads one
   * JavaScript module, so a split output (for example from `js.dynamicImport`)
   * fails the build instead of shipping without its other modules.
   */
  private def singleLinkedJsFile(report: Report, outDir: File): File = {
    val sourceMaps = report.publicModules.flatMap(_.sourceMapName).toSet
    val files      =
      Option(outDir.list()).toList.flatten
        .filterNot(name => name == ".DS_Store" || name.startsWith("._") || sourceMaps.contains(name))
        .sorted
    report.publicModules.map(_.jsFileName).toList match {
      case Nil                                   => sys.error("[golem] No public Scala.js modules were linked.")
      case List(main) if !(outDir / main).isFile =>
        sys.error(
          s"[golem] Scala.js linker output not found at ${outDir / main}; try running 'clean' then build again."
        )
      case List(main) if files == List(main) => outDir / main
      case _                                 =>
        sys.error(
          s"[golem] The Scala.js linker output contains files (${files.mkString(", ")}), but a Golem " +
            "component needs a single module. Remove js.dynamicImport, give every module initializer the same " +
            "module ID, and keep ModuleSplitStyle.FewestModules."
        )
    }
  }

  private def embeddedGuestBytes(
    fileName: String,
    cl: ClassLoader,
    repoRootFallback: File
  ): Array[Byte] = {
    val resourcePath = s"golem/wasm/$fileName"
    Option(cl.getResourceAsStream(resourcePath)) match {
      case Some(in) =>
        val bos = new ByteArrayOutputStream()
        try IO.transfer(in, bos)
        finally in.close()
        bos.toByteArray
      case None =>
        // Fallback for monorepo builds, where the plugin source is compiled into the meta-build.
        val candidate =
          repoRootFallback / "golem" / "sbt" / "src" / "main" / "resources" / "golem" / "wasm" / fileName
        if (candidate.exists()) IO.readBytes(candidate)
        else
          sys.error(
            s"[golem] Missing embedded resource '$resourcePath' (and no repo fallback at ${candidate.getAbsolutePath})."
          )
    }
  }

  private def writeGuestFile(out: File, bytes: Array[Byte]): Unit = {
    IO.createDirectory(out.getParentFile)
    val fos = new FileOutputStream(out)
    try fos.write(bytes)
    finally fos.close()
  }

  private def nameTableFile(artifact: GuestArtifact, wasm: File): File =
    wasm.getParentFile / artifact.nameTableFileName

  /** Writes the guest runtime WASM to `out` and its name table next to it. */
  private def writeGuestWasm(artifact: GuestArtifact, out: File, cl: ClassLoader, repoRootFallback: File): Unit = {
    writeGuestFile(out, embeddedGuestBytes(artifact.fileName, cl, repoRootFallback))
    writeGuestFile(
      nameTableFile(artifact, out),
      embeddedGuestBytes(artifact.nameTableFileName, cl, repoRootFallback)
    )
  }

  /** Whether `out` and the name table next to it match the embedded copies. */
  private def guestWasmCurrent(artifact: GuestArtifact, out: File, cl: ClassLoader, repoRootFallback: File): Boolean =
    sameSha256(out, sha256(embeddedGuestBytes(artifact.fileName, cl, repoRootFallback))) &&
      sameSha256(
        nameTableFile(artifact, out),
        sha256(embeddedGuestBytes(artifact.nameTableFileName, cl, repoRootFallback))
      )

  private def ensureGuestWasm(
    artifact: GuestArtifact,
    out: File,
    cl: ClassLoader,
    repoRootFallback: File,
    log: sbt.util.Logger
  ): File = {
    if (!guestWasmCurrent(artifact, out, cl, repoRootFallback)) {
      val reason = if (!out.exists() || out.length() == 0) "missing" else "out-of-date"
      log.info(s"[golem] ${artifact.fileName} is $reason at ${out.getAbsolutePath}; writing embedded copy.")
      writeGuestWasm(artifact, out, cl, repoRootFallback)
    }
    out
  }

  private def appGeneratedArtifactFile(projectRoot: File, fileName: String): File = {
    @annotation.tailrec
    def findAppRoot(dir: File): Option[File] =
      if (dir == null) None
      else {
        val manifest      = dir / "golem.yaml"
        val isAppManifest =
          manifest.exists() && IO.read(manifest).linesIterator.exists(line => line.trim.startsWith("app:"))
        if (isAppManifest) Some(dir) else findAppRoot(dir.getParentFile)
      }

    findAppRoot(projectRoot)
      .map(appRoot => appRoot / ".generated" / fileName)
      .getOrElse(projectRoot / ".generated" / fileName)
  }

  object autoImport {
    val golemOplogProcessor: SettingKey[Boolean] =
      settingKey[Boolean]("Prepare the oplog processor guest runtime instead of the ordinary agent guest runtime.")

    val golemBasePackage: SettingKey[Option[String]] =
      settingKey[Option[String]](
        "Base package whose @agentImplementation classes should be auto-registered (Scala.js)."
      )

    val golemAgentGuestWasmFile: SettingKey[File] =
      settingKey[File](
        "Where to write the selected guest runtime WASM for use by app manifests."
      )

    val golemWriteAgentGuestWasm: TaskKey[File] =
      taskKey[File]("Writes the selected guest runtime WASM to golemAgentGuestWasmFile.")

    val golemEnsureAgentGuestWasm: TaskKey[File] =
      taskKey[File](
        "Ensures the selected guest runtime WASM exists at golemAgentGuestWasmFile; writes it if missing."
      )

    val golemPrepare: TaskKey[Unit] =
      taskKey[Unit](
        "Prepares the app directory for golem-cli by ensuring the guest runtime WASM exists and is up-to-date."
      )

    val golemBuildComponent: InputKey[File] =
      inputKey[File](
        "Builds the Scala.js bundle and writes it to the provided output path for golem-cli."
      )

  }

  import autoImport._

  override def requires: Plugins      = plugins.JvmPlugin && ScalaJSPlugin
  override def trigger: PluginTrigger = noTrigger

  override def projectSettings: Seq[Def.Setting[_]] =
    Seq(
      // Make Scaladoc comments of already-compiled sources visible to the agent/tool
      // macros (Symbol.docstring) by reading docs back from TASTy.
      scalacOptions ++= {
        CrossVersion.partialVersion(scalaVersion.value) match {
          case Some((3, minor)) => Seq(if (minor >= 8) "-Xread-docs" else "-Yread-docs")
          case _                => Nil
        }
      },
      golemBasePackage        := None,
      golemOplogProcessor     := false,
      guestArtifact           := (if (golemOplogProcessor.value) OplogProcessorGuestArtifact else AgentGuestArtifact),
      golemAgentGuestWasmFile := {
        val projectRoot = (ThisProject / baseDirectory).value
        appGeneratedArtifactFile(projectRoot, guestArtifact.value.fileName)
      },
      golemWriteAgentGuestWasm := {
        val out = golemAgentGuestWasmFile.value
        val log = streams.value.log

        val repoRootFallback = (LocalRootProject / baseDirectory).value
        val artifact         = guestArtifact.value

        writeGuestWasm(artifact, out, getClass.getClassLoader, repoRootFallback)

        log.info(
          s"[golem] Wrote embedded ${artifact.fileName} and ${artifact.nameTableFileName} to ${out.getParentFile.getAbsolutePath}"
        )
        out
      },
      golemEnsureAgentGuestWasm := {
        Def.taskDyn {
          val out              = golemAgentGuestWasmFile.value
          val repoRootFallback = (LocalRootProject / baseDirectory).value
          val artifact         = guestArtifact.value

          if (guestWasmCurrent(artifact, out, getClass.getClassLoader, repoRootFallback)) Def.task(out)
          else
            Def.task {
              val reason = if (!out.exists() || out.length() == 0) "missing" else "out-of-date"
              streams.value.log.info(
                s"[golem] ${artifact.fileName} is $reason at ${out.getAbsolutePath}; writing embedded copy."
              )
              golemWriteAgentGuestWasm.value
            }
        }.value
      },
      golemPrepare := {
        golemEnsureAgentGuestWasm.value
        ()
      },
      golemBuildComponent := Def.inputTaskDyn {
        val args         = spaceDelimited("<component> <outFile> <agentWasmFile?>").parsed
        val component    = args.headOption.getOrElse(sys.error("Missing component name"))
        val outPath      = args.lift(1).getOrElse(".golem/scala.js")
        val agentWasmOpt = args.lift(2)
        Def.taskDyn {
          val out = file(outPath)
          val log = streams.value.log

          agentWasmOpt.foreach { p =>
            val target           = file(p)
            val artifact         = guestArtifact.value
            val repoRootFallback = (LocalRootProject / baseDirectory).value
            if (!guestWasmCurrent(artifact, target, getClass.getClassLoader, repoRootFallback)) {
              writeGuestWasm(artifact, target, getClass.getClassLoader, repoRootFallback)
              log.info(s"[golem] Wrote embedded ${artifact.fileName} to ${target.getAbsolutePath}")
            }
          }

          Def.task {
            log.info(s"[golem] Building Scala.js bundle for $component ...")
            val report = (Compile / ScalaJSPlugin.autoImport.fullLinkJS).value.data
            val outDir =
              (Compile / ScalaJSPlugin.autoImport.fullLinkJS / ScalaJSPlugin.autoImport.scalaJSLinkerOutputDirectory).value
            val jsFile = singleLinkedJsFile(report, outDir)
            IO.createDirectory(out.getParentFile)
            IO.copyFile(jsFile, out, preserveLastModified = true)
            log.info(s"[golem] Wrote Scala.js bundle to ${out.getAbsolutePath}")
            out
          }
        }
      }.evaluated,
      Compile / compile                             := (Compile / compile).dependsOn(golemPrepare).value,
      Compile / ScalaJSPlugin.autoImport.fastLinkJS :=
        (Compile / ScalaJSPlugin.autoImport.fastLinkJS).dependsOn(golemPrepare).value,
      Compile / ScalaJSPlugin.autoImport.fullLinkJS :=
        (Compile / ScalaJSPlugin.autoImport.fullLinkJS).dependsOn(golemPrepare).value,
      Compile / ScalaJSPlugin.autoImport.scalaJSModuleInitializers ++= {
        golemBasePackage.value.toList.map { basePackage =>
          ModuleInitializer.mainMethod(s"${AutoRegisterCodegen.generatedPackage(basePackage)}.RegisterAgents", "main")
        }
      },
      Compile / sourceGenerators += Def.task {
        val basePackageOpt = golemBasePackage.value
        val log            = streams.value.log
        val managedBase    = (Compile / sourceManaged).value / "golem" / "generated"

        {
          // Shared discovery: scan sources once for both auto-register and RPC codegen
          val scalaSources =
            (Compile / unmanagedSourceDirectories).value
              .flatMap(dir => (dir ** "*.scala").get)
              .distinct

          val discoveryInputs = scalaSources.map { f =>
            SourceDiscovery.SourceInput(f.getAbsolutePath, IO.read(f))
          }
          val discovered = SourceDiscovery.discover(discoveryInputs)

          val scalafmtConfig = {
            @annotation.tailrec
            def findConfig(dir: File): File =
              if (dir == null) (LocalRootProject / baseDirectory).value / ".scalafmt.conf"
              else {
                val candidate = dir / ".scalafmt.conf"
                if (candidate.exists()) candidate else findConfig(dir.getParentFile)
              }
            findConfig((ThisProject / baseDirectory).value)
          }

          def writeIfChanged(out: File, content: String): Unit =
            if (!out.exists() || IO.read(out) != content) IO.write(out, content)

          def cleanStale(root: File, validPaths: Set[File]): Unit =
            if (root.exists()) {
              val existing = (root ** "*.scala").get.toSet
              (existing -- validPaths).foreach { stale =>
                IO.delete(stale)
                log.debug(s"[golem] Removed stale generated file: ${stale.getAbsolutePath}")
              }
            }

          def writePipelineFiles(files: Seq[CodegenPipeline.GeneratedFile], root: File): Seq[File] =
            files.map { gf =>
              val out       = root / gf.relativePath
              val formatted =
                try formatCode(gf.content, scalafmtConfig, out.getAbsolutePath)
                catch {
                  case e: Throwable =>
                    log.warn(
                      s"[golem] scalafmt failed for ${gf.relativePath}: ${e.getMessage}; using unformatted output"
                    )
                    gf.content
                }
              writeIfChanged(out, formatted)
              out
            }

          val pipeline = CodegenPipeline.run(discovered, basePackageOpt, rpcEnabled = true)

          // Auto-register generation
          val autoRegFiles: Seq[File] = pipeline.autoRegister match {
            case None     => Nil
            case Some(ar) =>
              ar.warnings.foreach(w => log.warn(s"[golem] $w"))
              val autoRegRoot = managedBase / "autoregister"
              if (ar.files.isEmpty) { cleanStale(autoRegRoot, Set.empty); Nil }
              else {
                val written = writePipelineFiles(ar.files, autoRegRoot)
                cleanStale(autoRegRoot, written.toSet)
                log.info(
                  s"[golem] Generated Scala.js component registration for ${basePackageOpt.get} into ${ar.generatedPackage} (${ar.implCount} impls, ${ar.packageCount} pkgs)."
                )
                written
              }
          }

          // RPC companion generation
          val rpcFiles: Seq[File] = {
            pipeline.rpc.warnings.foreach(w => log.warn(s"[golem] $w"))
            val rpcRoot = managedBase / "rpc"
            if (pipeline.rpc.files.isEmpty) { cleanStale(rpcRoot, Set.empty); Nil }
            else {
              val written = writePipelineFiles(pipeline.rpc.files, rpcRoot)
              cleanStale(rpcRoot, written.toSet)
              log.info(s"[golem] Generated ${pipeline.rpc.files.size} typed RPC and middleware source file(s).")
              written
            }
          }

          autoRegFiles ++ rpcFiles
        }
      }.taskValue
    )
}
