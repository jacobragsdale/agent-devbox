// The platform writes the app's name into app.json when it makes the project, as JSON, so any characters are safe.
import app from "./app.json";

/** The app's name, shown at the top of the sidebar and in the browser's tab. */
export const appName: string = app.name;
