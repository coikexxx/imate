import { Suspense, lazy } from "react";
import { HashRouter, Route, Routes } from "react-router";
import Home from "./pages/Home";

const ProjectWizard = lazy(() => import("./pages/ProjectWizard"));
const Project = lazy(() => import("./pages/Project"));
const Settings = lazy(() => import("./pages/Settings"));

// 用 HashRouter：打包后的页面从本地文件协议加载，没有服务器来处理路径路由。
export default function App() {
  return (
    <HashRouter>
      <Suspense fallback={<div className="p-6 text-sm text-ink-secondary">正在加载页面…</div>}>
        <Routes>
          <Route path="/" element={<Home />} />
          <Route path="/new" element={<ProjectWizard />} />
          <Route path="/project/:id" element={<Project />} />
          <Route path="/settings" element={<Settings />} />
        </Routes>
      </Suspense>
    </HashRouter>
  );
}
