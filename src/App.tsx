// ============================================================
// Esfera v3 — App Principal
// Roteamento com proteção por autenticação e role
// ============================================================

import { BrowserRouter, Routes, Route, Navigate, useLocation } from "react-router-dom";
import { useAuth } from "./context/AuthContext";
import Layout, { ErrorBoundary } from "./components/Layout";
import LoginPage from "./pages/LoginPage";
import CompaniesTab from "./pages/CompaniesTab";
import PermissionsTab from "./pages/PermissionsTab";
import DashboardTab from "./pages/DashboardTab";
import DevicesTab from "./pages/DevicesTab";
import CampaignsTab from "./pages/CampaignsTab";
import CentralTab from "./pages/CentralTab";
import DispatchNumbersTab from "./pages/DispatchNumbersTab";
import AtendimentoCelularTab from "./pages/AtendimentoCelularTab";
import LogsTab from "./pages/LogsTab";
import SettingsTab from "./pages/SettingsTab";
import ToastContainer, { toast } from "./components/ui/ToastContainer";
import { listen } from "@tauri-apps/api/event";
import { ConfirmHost } from "./components/ui/Modal";
import { useEffect, type ReactNode } from "react";

// ---- Protected Route ----
function ProtectedRoute({ children }: { children: ReactNode }) {
  const { loggedIn } = useAuth();
  const location = useLocation();

  if (!loggedIn) {
    return <Navigate to="/login" state={{ from: location }} replace />;
  }

  return <>{children}</>;
}

// ---- Role Gate ----
function RoleGate({ roles, children }: { roles: string[]; children: ReactNode }) {
  const { user } = useAuth();

  if (!user || !roles.includes(user.role)) {
    return <Navigate to="/" replace />;
  }

  return <>{children}</>;
}

// ---- Company Gate (requer empresa selecionada) ----
function CompanyGate({ children }: { children: ReactNode }) {
  const { user, selectedCompanyId, enterCompany } = useAuth();

  // Gestor/Supervisor/Colaborador sem empresa ativa: restaura a empresa do próprio usuário.
  // (Antes redirecionava para "/", que mandava de volta para cá — laço infinito.)
  const restoreCompanyId =
    user && user.role !== "master" && selectedCompanyId === null && user.companyId ? user.companyId : null;
  useEffect(() => {
    if (restoreCompanyId !== null) enterCompany(restoreCompanyId);
  }, [restoreCompanyId, enterCompany]);

  if (!user) return <Navigate to="/login" replace />;

  // Master sem empresa selecionada → vai para companies
  if (user.role === "master" && selectedCompanyId === null) {
    return <Navigate to="/companies" replace />;
  }

  if (user.role !== "master" && selectedCompanyId === null) {
    if (restoreCompanyId !== null) return null; // restaurando no efeito acima
    return <Navigate to="/login" replace />;
  }

  return <>{children}</>;
}

// ---- Root Redirect ----
function RootRedirect() {
  const { user, selectedCompanyId } = useAuth();

  if (!user) return <Navigate to="/login" replace />;

  // Master sem empresa → Selecionar Empresa (/companies)
  if (user.role === "master" && selectedCompanyId === null) {
    return <Navigate to="/companies" replace />;
  }

  // Master com empresa → Dashboard
  if (user.role === "master") {
    return <Navigate to="/dashboard" replace />;
  }

  // Gestor, Supervisor, Colaborador → Dispositivos
  return <Navigate to="/devices" replace />;
}

// ---- App ----
function AppRoutes() {
  return (
    <Routes>
      {/* Login */}
      <Route path="/login" element={<LoginPage />} />

      {/* Protected Routes */}
      <Route
        element={
          <ProtectedRoute>
            <Layout />
          </ProtectedRoute>
        }
      >
        {/* Root Redirect */}
        <Route index element={<RootRedirect />} />

        {/* Companies (Master only) */}
        <Route
          path="/companies"
          element={
            <RoleGate roles={["master"]}>
              <CompaniesTab />
            </RoleGate>
          }
        />

        {/* Permissions (Master & Gestor) */}
        <Route
          path="/permissions"
          element={
            <RoleGate roles={["master", "gestor"]}>
              <PermissionsTab />
            </RoleGate>
          }
        />

        {/* Dashboard (requer empresa + master/gestor/supervisor) */}
        <Route
          path="/dashboard"
          element={
            <CompanyGate>
              <RoleGate roles={["master", "gestor", "supervisor"]}>
                <DashboardTab />
              </RoleGate>
            </CompanyGate>
          }
        />

        {/* Central: estado das automações, pendências e busca de devedor (master/gestor) */}
        <Route
          path="/central"
          element={
            <CompanyGate>
              <RoleGate roles={["master", "gestor"]}>
                <CentralTab />
              </RoleGate>
            </CompanyGate>
          }
        />

        {/* Tabs que requerem empresa */}
        <Route
          path="/devices"
          element={
            <CompanyGate>
              <DevicesTab />
            </CompanyGate>
          }
        />
        <Route
          path="/campaigns"
          element={
            <CompanyGate>
              <RoleGate roles={["master", "gestor"]}>
                <CampaignsTab />
              </RoleGate>
            </CompanyGate>
          }
        />
        <Route
          path="/dispatch-numbers"
          element={
            <CompanyGate>
              <RoleGate roles={["master", "gestor"]}>
                <DispatchNumbersTab />
              </RoleGate>
            </CompanyGate>
          }
        />
        <Route
          path="/atendimento-celular"
          element={
            <CompanyGate>
              <RoleGate roles={["master", "gestor"]}>
                <AtendimentoCelularTab />
              </RoleGate>
            </CompanyGate>
          }
        />
        {/* A antiga "Automações" virou a Central */}
        <Route path="/automations" element={<Navigate to="/central" replace />} />
        <Route
          path="/logs"
          element={
            <CompanyGate>
              <LogsTab />
            </CompanyGate>
          }
        />
        <Route
          path="/settings"
          element={
            <CompanyGate>
              <RoleGate roles={["master", "gestor"]}>
                <SettingsTab />
              </RoleGate>
            </CompanyGate>
          }
        />
      </Route>

      {/* Catch all */}
      <Route path="*" element={<Navigate to="/" replace />} />
    </Routes>
  );
}

export default function App() {
  const { user } = useAuth();
  const role = user?.role;
  const companyId = user?.companyId;
  useEffect(() => {
    if (role !== "master" && role !== "gestor") return;
    const unlisten = listen<{ companyId: number; deviceName: string; reason: string }>("typing-quality-alert", ({ payload }) => {
      if (role === "master" || companyId === payload.companyId) {
        toast.warning("Disparo pausado no aparelho", `${payload.deviceName}: ${payload.reason}`);
      }
    });
    return () => { void unlisten.then((dispose) => dispose()).catch(() => {}); };
  }, [role, companyId]);
  return (
    <BrowserRouter>
      {/* Último recurso: erro fora das telas (ex.: no cabeçalho) não deixa a janela em branco */}
      <ErrorBoundary fullPage>
        <AppRoutes />
      </ErrorBoundary>
      {/* Notificações (toast.*) e confirmações (confirmDialog) disponíveis em todas as telas */}
      <ToastContainer />
      <ConfirmHost />
    </BrowserRouter>
  );
}
// ref: vpm-517e566c8c
