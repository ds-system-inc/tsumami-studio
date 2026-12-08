// Tsumami Studio の UI(Scalactive / Scala.js). Vite がこのプロジェクトをビルドし、Tauri が dist を読み込む
ThisBuild / scalaVersion := "3.3.7"

lazy val frontend = project
  .in(file("."))
  .enablePlugins(ScalaJSPlugin, ScalactivePlugin)
  .settings(
    name := "tsumami-frontend",
    scalaJSUseMainModuleInitializer := true,
    scalaJSLinkerConfig ~= { _.withModuleKind(ModuleKind.ESModule) },
    libraryDependencies += "io.github.ondeoma" %%% "scalactive" % "0.7.2",
    scalacOptions ++= Seq("-deprecation", "-feature")
  )
