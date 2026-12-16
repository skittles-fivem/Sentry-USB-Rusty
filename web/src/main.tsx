import { StrictMode } from "react"
import { createRoot } from "react-dom/client"
import "./index.css"
import App from "./App"
import { DeveloperWatermark } from "./components/layout/DeveloperBuild"
import { UpdatedNotice } from "./components/layout/UpdatedNotice"

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App />
    <DeveloperWatermark />
    <UpdatedNotice />
  </StrictMode>
)
