import React, { useState } from 'react';
import { createRoot } from 'react-dom/client';

function Counter() {
  const [count, setCount] = useState(0);
  return <button className="button primary" onClick={() => setCount(count + 1)}>React count: {count}</button>;
}

const island = document.getElementById('react-counter');
if (island) createRoot(island).render(<Counter />);
