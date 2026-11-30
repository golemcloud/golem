import sbt.*
import sbt.Keys.*
import org.portablescala.sbtplatformdeps.PlatformDepsPlugin.autoImport.*
import sbtcrossproject.CrossPlugin.autoImport.*
import scalajscrossproject.ScalaJSCrossPlugin.autoImport.*
import org.scalajs.jsenv.nodejs.NodeJSEnv
import org.scalajs.linker.interface.ModuleKind

// ---------------------------------------------------------------------------
// Scala versions
// ---------------------------------------------------------------------------

val Scala3Golem = "3.8.2"
val Scala212    = "2.12.21"

// ---------------------------------------------------------------------------
// Global settings
// ---------------------------------------------------------------------------

ThisBuild / organization    := "cloud.golem"
ThisBuild / scalaVersion    := Scala3Golem
ThisBuild / dynverTagPrefix := "golem-scala-v"
ThisBuild / licenses        := List("Golem Source License v1.1" -> url("http://license.golem.cloud/LICENSE"))
ThisBuild / homepage        := Some(url("https://github.com/golemcloud/golem"))
ThisBuild / scmInfo         := Some(
  ScmInfo(
    url("https://github.com/golemcloud/golem"),
    "scm:git@github.com:golemcloud/golem.git"
  )
)
ThisBuild / developers := List(
  Developer("vigoo", "Daniel Vigovszky", "daniel.vigovszky@gmail.com", url("https://github.com/vigoo")),
  Developer("jdegoes", "John De Goes", "john@degoes.net", url("https://github.com/jdegoes"))
)
ThisBuild / initialize := {
  val _           = (ThisBuild / initialize).value
  val javaVersion = java.lang.Runtime.version().feature()
  if (javaVersion < 21) sys.error(s"The Golem Scala SDK requires JDK 21 or newer (found JDK $javaVersion)")
}

Global / onChangedBuildSource := ReloadOnSourceChanges

// ---------------------------------------------------------------------------
// Dependency versions
// ---------------------------------------------------------------------------

val ujsonVersion               = "3.1.0"
val scalametaVersion           = "4.14.7"
val munitVersion               = "1.1.0"
val zioTestVersion             = "2.1.24"
val zioSchemaDerivationVersion = "1.8.3"
val scalaJavaTimeVersion       = "2.6.0"
val zioHttpVersion             = "3.0.1"
val zioProcessVersion          = "0.8.0"
val scalafmtDynamicVersion     = "3.10.4"

// ---------------------------------------------------------------------------
// zio-blocks dependency helper
// ---------------------------------------------------------------------------

val zioBlocksVersion = "0.0.54"

def zioBlocksDep(name: String) = Def.setting {
  "dev.zio" %%% s"zio-blocks-$name" % zioBlocksVersion
}

def zioBlocksDepJvm(name: String) = Def.setting {
  "dev.zio" %% s"zio-blocks-$name" % zioBlocksVersion
}

// ---------------------------------------------------------------------------
// Common settings
// ---------------------------------------------------------------------------

lazy val commonSettings = Seq(
  testFrameworks += new TestFramework("zio.test.sbt.ZTestFramework"),
  scalacOptions ++= {
    CrossVersion.partialVersion(scalaVersion.value) match {
      case Some((3, minor)) if minor >= 5 => Seq("-experimental")
      case _                              => Nil
    }
  },
  // Make Scaladoc comments of already-compiled sources visible to the agent/tool
  // macros (Symbol.docstring) by reading docs back from TASTy.
  scalacOptions ++= {
    CrossVersion.partialVersion(scalaVersion.value) match {
      case Some((3, minor)) => Seq(if (minor >= 8) "-Xread-docs" else "-Yread-docs")
      case _                => Nil
    }
  }
)

lazy val jsSettings = Seq(
  Test / parallelExecution := false
)

// ---------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------

lazy val root = (project in file("."))
  .aggregate(
    model.jvm,
    model.js,
    core,
    macros,
    codegen,
    sbtPlugin,
    testAgents,
    emptyAutoRegisterFixture,
    toolExportsFixture,
    agentExportsFixture,
    mixedExportsFixture,
    clientExportsFixture,
    middlewareGuestLinkFixture,
    integrationTests
  )
  .settings(
    name           := "golem-scala",
    publish / skip := true
  )

// --- model (cross JVM + JS, CrossType.Pure) --------------------------------

lazy val model = crossProject(JVMPlatform, JSPlatform)
  .crossType(CrossType.Pure)
  .in(file("model"))
  .settings(commonSettings)
  .settings(
    name := "golem-scala-model",
    libraryDependencies ++= Seq(
      zioBlocksDep("schema").value,
      zioBlocksDep("streams").value,
      "io.github.cquiroz" %%% "scala-java-time" % scalaJavaTimeVersion,
      "dev.zio"           %%% "zio-test"        % zioTestVersion % Test,
      "dev.zio"           %%% "zio-test-sbt"    % zioTestVersion % Test
    )
  )
  .jvmSettings(
    Test / unmanagedResourceDirectories += (ThisBuild / baseDirectory).value.getParentFile.getParentFile /
      "golem-service-base" / "tests" / "fixtures" / "http-handlers",
    Test / unmanagedResourceDirectories += (ThisBuild / baseDirectory).value.getParentFile.getParentFile /
      "test-data" / "config-conformance",
    Test / unmanagedResourceDirectories += (ThisBuild / baseDirectory).value.getParentFile.getParentFile /
      "test-data" / "schema-conformance",
    // The shared PrincipalRef text-form vectors.
    Test / unmanagedResourceDirectories += (ThisBuild / baseDirectory).value.getParentFile.getParentFile /
      "test-data" / "caller-identity",
    Test / unmanagedResources / excludeFilter := HiddenFileFilter || "README.md",
    Compile / unmanagedSourceDirectories ++= Seq(
      (ThisBuild / baseDirectory).value / "model" / ".jvm" / "src" / "main" / "scala"
    ),
    Test / unmanagedSourceDirectories ++= Seq(
      (ThisBuild / baseDirectory).value / "model" / ".jvm" / "src" / "test" / "scala"
    ),
    libraryDependencies ++= Seq(
      "com.lihaoyi" %% "ujson"                 % ujsonVersion,
      "dev.zio"     %% "zio-schema-derivation" % zioSchemaDerivationVersion % Test
    )
  )
  .jsSettings(jsSettings)

// --- core (JS only) --------------------------------------------------------

lazy val core = project
  .in(file("core/js"))
  .enablePlugins(org.scalajs.sbtplugin.ScalaJSPlugin)
  .dependsOn(model.js, macros)
  .settings(commonSettings)
  .settings(jsSettings)
  .settings(
    name := "golem-scala-core",
    libraryDependencies ++= Seq(
      "dev.zio"           %%% "zio-test"                   % zioTestVersion       % Test,
      "dev.zio"           %%% "zio-test-sbt"               % zioTestVersion       % Test,
      "io.github.cquiroz" %%% "scala-java-time"            % scalaJavaTimeVersion % Test,
      "io.github.cquiroz" %%% "scala-java-time-tzdb"       % scalaJavaTimeVersion % Test,
      "io.github.cquiroz" %%% "scala-java-locales"         % "1.5.4"              % Test,
      "io.github.cquiroz" %%% "locales-full-currencies-db" % "1.5.4"              % Test
    ),
    Test / scalaJSLinkerConfig ~= (_.withModuleKind(ModuleKind.CommonJSModule)),
    Test / jsEnv := {
      val moduleLoader = (Test / sourceDirectory).value / "js" / "schema-value-stream-module-loader.cjs"
      new NodeJSEnv(NodeJSEnv.Config().withArgs(List("--require", moduleLoader.getAbsolutePath)))
    }
  )

// --- macros (JVM only) -----------------------------------------------------

lazy val macros = project
  .in(file("macros"))
  .dependsOn(model.jvm)
  .settings(commonSettings)
  .settings(
    name := "golem-scala-macros",
    libraryDependencies ++= Seq(
      "dev.zio"     %% "zio-test"              % zioTestVersion             % Test,
      "dev.zio"     %% "zio-test-sbt"          % zioTestVersion             % Test,
      "com.lihaoyi" %% "ujson"                 % ujsonVersion               % Test,
      "dev.zio"     %% "zio-schema-derivation" % zioSchemaDerivationVersion % Test
    )
  )

// --- codegen (JVM only) ----------------------------------------------------

lazy val codegen = project
  .in(file("codegen"))
  .settings(commonSettings)
  .settings(
    name         := "golem-scala-codegen",
    scalaVersion := Scala3Golem,
    // sbt 1.x loads plugins with Scala 2.12; Mill loads these same sources with
    // Scala 3. This is a build-tool implementation constraint, not SDK support
    // for Scala 2 applications.
    crossScalaVersions := Seq(Scala212, Scala3Golem),
    Test / unmanagedResourceDirectories += (ThisBuild / baseDirectory).value.getParentFile.getParentFile /
      "golem-service-base" / "tests" / "fixtures" / "http-handlers",
    libraryDependencies ++= Seq(
      "org.scalameta" %% "scalameta" % scalametaVersion,
      "com.lihaoyi"   %% "ujson"     % ujsonVersion,
      "org.scalameta" %% "munit"     % munitVersion % Test
    )
  )

// --- sbt plugin (2.12 only) ------------------------------------------------

lazy val sbtPlugin = project
  .in(file("sbt"))
  .enablePlugins(SbtPlugin)
  .dependsOn(codegen)
  .settings(
    name               := "golem-scala-sbt",
    scalaVersion       := Scala212,
    crossScalaVersions := Seq(Scala212),
    sbtVersion         := "1.12.0",
    addSbtPlugin("org.scala-js" % "sbt-scalajs" % "1.22.0"),
    libraryDependencies += "org.scalameta" %% "scalafmt-dynamic" % scalafmtDynamicVersion
  )

// --- test-agents (JS, not published) ---------------------------------------

lazy val testAgents = project
  .in(file("test-agents"))
  .enablePlugins(org.scalajs.sbtplugin.ScalaJSPlugin, golem.sbt.GolemPlugin)
  .dependsOn(core, macros)
  .settings(commonSettings)
  .settings(jsSettings)
  .settings(
    name                                              := "golem-scala-test-agents",
    golem.sbt.GolemPlugin.autoImport.golemBasePackage := Some("example"),
    publish / skip                                    := true,
    scalaJSUseMainModuleInitializer                   := false,
    scalaJSLinkerConfig ~= {
      _.withModuleKind(org.scalajs.linker.interface.ModuleKind.ESModule)
    },
    Test / scalaJSLinkerConfig ~= {
      _.withModuleKind(org.scalajs.linker.interface.ModuleKind.CommonJSModule)
    },
    Test / test / skip := true, // requires golem runtime
    libraryDependencies ++= Seq(
      zioBlocksDep("schema").value,
      "io.github.cquiroz" %%% "scala-java-time"      % scalaJavaTimeVersion,
      "io.github.cquiroz" %%% "scala-java-time-tzdb" % scalaJavaTimeVersion,
      "dev.zio"           %%% "zio-http"             % zioHttpVersion
    ),
    scalacOptions += "-Wconf:cat=unused:s"
  )

// --- empty auto-registration fixture (JS, not published) -------------------

lazy val emptyAutoRegisterFixture = project
  .in(file("test-empty-auto-register"))
  .enablePlugins(org.scalajs.sbtplugin.ScalaJSPlugin, golem.sbt.GolemPlugin)
  .dependsOn(core, macros)
  .settings(
    name                                              := "golem-scala-empty-auto-register-fixture",
    golem.sbt.GolemPlugin.autoImport.golemBasePackage := Some("emptyfixture"),
    publish / skip                                    := true,
    scalaJSUseMainModuleInitializer                   := false,
    scalaJSLinkerConfig ~= {
      _.withModuleKind(org.scalajs.linker.interface.ModuleKind.ESModule)
    }
  )

lazy val staticConfigFixture = project
  .in(file("test-static-config"))
  .enablePlugins(org.scalajs.sbtplugin.ScalaJSPlugin, golem.sbt.GolemPlugin)
  .dependsOn(core, macros)
  .settings(commonSettings)
  .settings(jsSettings)
  .settings(
    golem.sbt.GolemPlugin.autoImport.golemBasePackage := Some("staticconfig"),
    publish / skip                                    := true,
    scalaJSUseMainModuleInitializer                   := false,
    scalaJSLinkerConfig ~= (_.withModuleKind(org.scalajs.linker.interface.ModuleKind.ESModule))
  )

// --- capability-sensitive guest export fixtures (JS, not published) -------

def capabilityFixture(id: String, capabilities: String*) =
  Project(id, file(s"test-capability-exports/$id"))
    .enablePlugins(org.scalajs.sbtplugin.ScalaJSPlugin, golem.sbt.GolemPlugin)
    .dependsOn(core, macros)
    .settings(commonSettings)
    .settings(jsSettings)
    .settings(
      golem.sbt.GolemPlugin.autoImport.golemBasePackage := Some("capabilityfixture"),
      publish / skip                                    := true,
      Compile / unmanagedSourceDirectories ++= capabilities.map { capability =>
        (ThisBuild / baseDirectory).value / "test-capability-exports" / "src" / capability
      },
      scalaJSUseMainModuleInitializer := false,
      scalaJSLinkerConfig ~= (_.withModuleKind(org.scalajs.linker.interface.ModuleKind.ESModule))
    )

lazy val toolExportsFixture   = capabilityFixture("toolExportsFixture", "tool")
lazy val agentExportsFixture  = capabilityFixture("agentExportsFixture", "agent")
lazy val mixedExportsFixture  = capabilityFixture("mixedExportsFixture", "agent", "tool", "middleware")
lazy val clientExportsFixture = capabilityFixture("clientExportsFixture", "client")

// --- middleware guest link fixture (JS, not published) ---------------------

lazy val middlewareGuestLinkFixture = project
  .in(file("test-middleware-guest-link"))
  .enablePlugins(org.scalajs.sbtplugin.ScalaJSPlugin, golem.sbt.GolemPlugin)
  .dependsOn(core, macros)
  .settings(commonSettings)
  .settings(jsSettings)
  .settings(
    name                                              := "golem-scala-middleware-guest-link-fixture",
    golem.sbt.GolemPlugin.autoImport.golemBasePackage := Some("capabilityfixture"),
    publish / skip                                    := true,
    Compile / unmanagedSourceDirectories +=
      (ThisBuild / baseDirectory).value / "test-capability-exports" / "src" / "middleware",
    scalaJSUseMainModuleInitializer := false,
    scalaJSLinkerConfig ~= {
      _.withModuleKind(org.scalajs.linker.interface.ModuleKind.ESModule)
    }
  )

// --- build plugin fixtures shared with the Mill build (JS, not published) --
// scripts/test-build-plugins.sh builds these sources with both plugins and compares the bundles.

def buildPluginFixture(id: String, dir: String) =
  Project(id, file(s"test-build-plugins/$dir"))
    .enablePlugins(org.scalajs.sbtplugin.ScalaJSPlugin, golem.sbt.GolemPlugin)
    .settings(
      scalaVersion                    := "3.3.7",
      crossScalaVersions              := Seq("3.3.7"),
      publish / skip                  := true,
      scalaJSUseMainModuleInitializer := true,
      scalaJSLinkerConfig ~= { config =>
        config
          .withModuleKind(org.scalajs.linker.interface.ModuleKind.ESModule)
          .withOutputPatterns(config.outputPatterns.withSourceMapFile("%s.sourcemap"))
      }
    )

lazy val singleModuleFixture  = buildPluginFixture("singleModuleFixture", "single-module")
lazy val dynamicImportFixture = buildPluginFixture("dynamicImportFixture", "dynamic-import")

// --- integration-tests (JVM, not published) --------------------------------

lazy val integrationTests = project
  .in(file("integration-tests"))
  .settings(commonSettings)
  .settings(
    name                     := "golem-scala-integration-tests",
    publish / skip           := true,
    fork                     := true,
    Test / parallelExecution := false,
    Test / envVars ++= sys.env
      .get("GOLEM_TS_PACKAGES_PATH")
      .map(v => Map("GOLEM_TS_PACKAGES_PATH" -> v))
      .getOrElse(Map.empty),
    libraryDependencies ++= Seq(
      "dev.zio" %% "zio-test"     % zioTestVersion    % Test,
      "dev.zio" %% "zio-test-sbt" % zioTestVersion    % Test,
      "dev.zio" %% "zio-process"  % zioProcessVersion % Test
    )
  )

// ---------------------------------------------------------------------------
// Command aliases
// ---------------------------------------------------------------------------

addCommandAlias(
  "golemTestAll",
  s"""; ++$Scala3Golem
     ; modelJVM/test
     ; modelJS/test
     ; core/test
     ; macros/test
     ; testAgents/fastLinkJS
     """.stripMargin
)

// The one command list for a local publish; `cargo make build-sdk-scala` and CI run this alias.
// The projects publish one at a time because the sbt plugin and the 2.12 codegen build only
// for Scala 2.12, so a plain `+publishLocal` gives conflicting cross-version suffixes.
addCommandAlias(
  "golemPublishLocal",
  s"""; set every version := "0.0.0-SNAPSHOT"
     ; ++$Scala3Golem
     ; modelJVM/publishLocal
     ; modelJS/publishLocal
     ; macros/publishLocal
     ; core/publishLocal
     ; codegen/publishLocal
     ; ++$Scala212
     ; codegen/publishLocal
     ; sbtPlugin/publishLocal
     """.stripMargin
)
