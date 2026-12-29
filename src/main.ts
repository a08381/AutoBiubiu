import { mount } from 'svelte';
import App from './App.svelte';
import './app.css';

const target = document.getElementById('app');
if (!target) throw new Error('缺少应用挂载节点 #app。');

let initialTheme: 'light' | 'dark' | 'system' = 'light';
try {
  const saved = window.localStorage.getItem('autobiubiu-theme');
  if (saved === 'dark' || saved === 'system') initialTheme = saved;
} catch { /* 存储不可用时使用浅色。 */ }
const dark = initialTheme === 'dark' || (initialTheme === 'system' && window.matchMedia('(prefers-color-scheme: dark)').matches);
document.documentElement.dataset.theme = dark ? 'dark' : 'light';
const app = mount(App, { target, props: { initialTheme } });
export default app;
