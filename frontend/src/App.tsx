import { RouterProvider } from "react-router-dom";

import { createConsoleClients } from "@/api/clients";
import { ClientsProvider } from "@/api/clients-provider";
import { createConsoleSession } from "@/api/console-session";
import { consoleManagementOrigin } from "@/api/management-origin";
import { ConsoleAccessGate } from "@/app/console-access-gate";
import { AppErrorBoundary } from "@/app/console-error-page";
import { router } from "@/app/router";
import { ThemeProvider } from "@/theme/theme-provider";

const session = createConsoleSession(consoleManagementOrigin());
const clients = createConsoleClients(session);

function App() {
  return (
    <AppErrorBoundary>
      <ThemeProvider>
        <ConsoleAccessGate session={session}>
          <ClientsProvider clients={clients}>
            <RouterProvider router={router} />
          </ClientsProvider>
        </ConsoleAccessGate>
      </ThemeProvider>
    </AppErrorBoundary>
  );
}

export default App;
