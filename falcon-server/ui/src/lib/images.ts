// Where an `<img>` gets a still: the session cookie goes with any request the
// browser makes.
export const stillPath = (id: string): string => `/api/stills/${id}/image`;
