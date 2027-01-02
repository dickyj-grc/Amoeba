import React, { useEffect, useRef, useState } from 'react';
import { api, ApiError } from './api/client';
import { CliInfoModal } from './components/CliInfoModal';
import { ConnectCard } from './components/ConnectCard';
import { ConnectionsModal } from './components/ConnectionsModal';
import { KeysModal } from './components/KeysModal';
import { UsersModal } from './components/UsersModal';
import { ActivityModal } from './components/ActivityModal';
import { ExternalCatalogModal } from './components/ExternalCatalogModal';
import { DeployModal } from './components/DeployModal';
import { LoginModal } from './components/LoginModal';
import { Navbar } from './components/Navbar';
import { ServicesTable } from './components/ServicesTable';
import { ServiceSettingsModal } from './components/ServiceSettingsModal';
import { ServiceTokenModal } from './components/ServiceTokenModal';
import { StatsCards } from './components/StatsCards';
import { TestEndpointModal } from './components/TestEndpointModal';
import { ServiceItem } from './types/amoeba';
import { sameServices } from './lib/services';

export const App: React.FC = () => {
  const [isAuthenticated, setIsAuthenticated] = useState<boolean>(!!api.getToken());
  const [services, setServices] = useState<ServiceItem[]>([]);
  // True only while a load the user is waiting on runs: the first one and the
  // Refresh button. The 3-second background refresh stays silent so the page
  // does not flicker.
  const [isLoading, setIsLoading] = useState<boolean>(false);
  const [isDeployOpen, setIsDeployOpen] = useState<boolean>(false);
  const [isExternalOpen, setIsExternalOpen] = useState(false);
  const [isCliOpen, setIsCliOpen] = useState<boolean>(false);
  const [isConnectionsOpen, setIsConnectionsOpen] = useState<boolean>(false);
  const [isKeysOpen, setIsKeysOpen] = useState<boolean>(false);
  const [isUsersOpen, setIsUsersOpen] = useState<boolean>(false);
  const [isActivityOpen, setIsActivityOpen] = useState<boolean>(false);
  const [selectedTestService, setSelectedTestService] = useState<ServiceItem | null>(null);
  const [selectedTokenService, setSelectedTokenService] = useState<string | null>(null);
  const [settingsService, setSettingsService] = useState<ServiceItem | null>(null);
  const inFlight = useRef(false);

  const fetchServices = async (options: { silent?: boolean } = {}) => {
    if (!api.getToken()) {
      setIsAuthenticated(false);
      return;
    }
    // Skip a background tick while the previous load is still running.
    if (options.silent && inFlight.current) return;
    inFlight.current = true;
    if (!options.silent) setIsLoading(true);
    try {
      const data = await api.listApps();
      // Keep the same array when nothing changed, so React skips the re-render.
      setServices((prev) => (sameServices(prev, data) ? prev : data));
      setIsAuthenticated(true);
    } catch (err) {
      // If unauthorized, token is cleared by client
      if (!api.getToken()) {
        setIsAuthenticated(false);
      }
      // Locked down: only the keys can be worked on, so go there.
      if (!options.silent && err instanceof ApiError && err.status === 503) {
        setIsKeysOpen(true);
      }
    } finally {
      inFlight.current = false;
      if (!options.silent) setIsLoading(false);
    }
  };

  useEffect(() => {
    const handleUnauthorized = () => setIsAuthenticated(false);
    window.addEventListener('amoeba:unauthorized', handleUnauthorized);

    if (isAuthenticated) {
      fetchServices();
      // Auto-refresh lifecycle state every 3 seconds for scale-to-zero live
      // updates, while the tab is visible.
      const interval = setInterval(() => {
        if (!document.hidden) fetchServices({ silent: true });
      }, 3000);
      return () => {
        clearInterval(interval);
        window.removeEventListener('amoeba:unauthorized', handleUnauthorized);
      };
    }

    return () => window.removeEventListener('amoeba:unauthorized', handleUnauthorized);
  }, [isAuthenticated]);

  const handleLogout = () => {
    api.clearToken();
    setIsAuthenticated(false);
    setServices([]);
  };

  const handleUninstall = async (name: string) => {
    await api.uninstallApp(name);
    await fetchServices();
  };

  return (
    <div className="min-h-screen bg-background text-foreground flex flex-col selection:bg-primary/20 selection:text-primary">
      <Navbar
        onOpenDeploy={() => setIsDeployOpen(true)}
        onConnectExternal={() => setIsExternalOpen(true)}
        onLogout={handleLogout}
        onOpenCli={() => setIsCliOpen(true)}
        onOpenConnections={() => setIsConnectionsOpen(true)}
        onOpenKeys={() => setIsKeysOpen(true)}
        onOpenUsers={() => setIsUsersOpen(true)}
        onOpenActivity={() => setIsActivityOpen(true)}
        isAuthenticated={isAuthenticated}
      />

      <main className="flex-1 max-w-7xl w-full mx-auto px-4 sm:px-6 lg:px-8 py-8">
        {isAuthenticated && <ConnectCard />}
        <StatsCards services={services} isLoading={isLoading && services.length === 0} />

        <ServicesTable
          services={services}
          isLoading={isLoading}
          onRefresh={() => fetchServices()}
          onUninstall={handleUninstall}
          onTestEndpoint={(s) => setSelectedTestService(s)}
          onIssueToken={(name) => setSelectedTokenService(name)}
          onOpenSettings={(s) => setSettingsService(s)}
        />
      </main>

      <footer className="border-t border-border/60 py-6 text-center text-xs text-muted-foreground">
        <p>Amoeba L7 Compute Gateway • Rust (Axum) & React Control Plane</p>
      </footer>

      {/* Modals */}
      <LoginModal
        isOpen={!isAuthenticated}
        onSuccess={() => {
          setIsAuthenticated(true);
          fetchServices();
        }}
      />

      <DeployModal
        isOpen={isDeployOpen}
        onClose={() => setIsDeployOpen(false)}
        onDeploySuccess={() => fetchServices()}
        services={services}
      />

      <TestEndpointModal
        key={selectedTestService?.name ?? 'none'}
        service={selectedTestService}
        onClose={() => setSelectedTestService(null)}
      />

      <ServiceTokenModal
        key={selectedTokenService ?? 'none'}
        serviceName={selectedTokenService}
        mcpPath={services.find((s) => s.name === selectedTokenService)?.interface?.path}
        onClose={() => setSelectedTokenService(null)}
      />

      <ServiceSettingsModal
        key={settingsService?.name ?? 'none'}
        service={settingsService}
        onClose={() => setSettingsService(null)}
        onSaved={() => fetchServices()}
      />

      <KeysModal isOpen={isKeysOpen} onClose={() => setIsKeysOpen(false)} />

      <UsersModal isOpen={isUsersOpen} onClose={() => setIsUsersOpen(false)} />

      <ActivityModal isOpen={isActivityOpen} onClose={() => setIsActivityOpen(false)} />
      {isExternalOpen && <ExternalCatalogModal onClose={() => setIsExternalOpen(false)} onConnected={name => {
        setIsExternalOpen(false);
        api.listApps().then(updated => {
          setServices(updated);
          setSettingsService(updated.find(service => service.name === name) ?? null);
        }).catch(() => { void fetchServices(); });
      }} />}

      <ConnectionsModal isOpen={isConnectionsOpen} onClose={() => setIsConnectionsOpen(false)} />

      <CliInfoModal
        isOpen={isCliOpen}
        onClose={() => setIsCliOpen(false)}
      />
    </div>
  );
};
